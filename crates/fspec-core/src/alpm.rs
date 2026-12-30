//! pacman's versions and dependencies, for telling before anything runs whether one package is
//! enough for what another asks. The order is the one vercmp(8) documents.

use std::cmp::Ordering;

/// `name`, or `name>=1:2.0-1`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dep<'a> {
    pub name: &'a str,
    pub wants: Option<(&'a str, &'a str)>,
}

impl<'a> Dep<'a> {
    pub fn parse(text: &'a str) -> Dep<'a> {
        let Some(at) = text.find(['=', '<', '>']) else { return Dep { name: text, wants: None } };
        let (name, rest) = text.split_at(at);
        let sign = if rest[1..].starts_with('=') { 2 } else { 1 };
        Dep { name, wants: Some((&rest[..sign], &rest[sign..])) }
    }

    /// Whether `name` at `version` answers it. Something provided without a version answers only
    /// who asks for none.
    pub fn met_by(&self, name: &str, version: Option<&str>) -> bool {
        if self.name != name {
            return false;
        }
        let Some((sign, wanted)) = self.wants else { return true };
        let Some(order) = version.map(|v| vercmp(v, wanted)) else { return false };
        match sign {
            "=" | "==" => order == Ordering::Equal,
            ">=" => order != Ordering::Less,
            "<=" => order != Ordering::Greater,
            ">" => order == Ordering::Greater,
            _ => order == Ordering::Less,
        }
    }
}

/// `[epoch:]version[-release]`. A release counts only when both have one.
pub fn vercmp(a: &str, b: &str) -> Ordering {
    let ((ae, av, ar), (be, bv, br)) = (parts(a), parts(b));
    segments(ae, be).then_with(|| segments(av, bv)).then_with(|| match (ar, br) {
        (Some(a), Some(b)) => segments(a, b),
        _ => Ordering::Equal,
    })
}

fn parts(v: &str) -> (&str, &str, Option<&str>) {
    let (epoch, rest) = match v.split_once(':') {
        Some((e, rest)) if e.bytes().all(|b| b.is_ascii_digit()) => (if e.is_empty() { "0" } else { e }, rest),
        _ => ("0", v),
    };
    match rest.rsplit_once('-') {
        Some((version, release)) => (epoch, version, Some(release)),
        None => (epoch, rest, None),
    }
}

/// Runs of digits compare as numbers and runs of letters as text, and a number is newer than
/// letters. What is left over makes a version newer, unless it is letters: `1.0rc < 1.0 < 1.0.1`.
fn segments(mut a: &str, mut b: &str) -> Ordering {
    let run = |s: &str, of: fn(&char) -> bool| s.chars().take_while(of).map(char::len_utf8).sum::<usize>();
    while !a.is_empty() && !b.is_empty() {
        let gap = |s: &str| run(s, |c| !c.is_ascii_alphanumeric());
        let (gap_a, gap_b) = (gap(a), gap(b));
        (a, b) = (&a[gap_a..], &b[gap_b..]);
        if a.is_empty() || b.is_empty() {
            break;
        }
        if gap_a != gap_b {
            return gap_a.cmp(&gap_b);
        }
        let number = a.starts_with(|c: char| c.is_ascii_digit());
        let of: fn(&char) -> bool = if number { char::is_ascii_digit } else { char::is_ascii_alphabetic };
        let (one, rest_a) = a.split_at(run(a, of));
        let (two, rest_b) = b.split_at(run(b, of));
        if two.is_empty() {
            return if number { Ordering::Greater } else { Ordering::Less };
        }
        let order = match number {
            true => {
                let (one, two) = (one.trim_start_matches('0'), two.trim_start_matches('0'));
                one.len().cmp(&two.len()).then_with(|| one.cmp(two))
            }
            false => one.cmp(two),
        };
        if order != Ordering::Equal {
            return order;
        }
        (a, b) = (rest_a, rest_b);
    }
    let letters = |s: &str| s.starts_with(|c: char| c.is_ascii_alphabetic());
    match (a.is_empty(), b.is_empty()) {
        (true, true) => Ordering::Equal,
        (true, false) => {
            if letters(b) {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        _ => {
            if letters(a) {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_order_as_vercmp_documents() {
        for list in [
            &["1.0a", "1.0b", "1.0beta", "1.0p", "1.0pre", "1.0rc", "1.0", "1.0.a", "1.0.1"][..],
            &["1", "1.0", "1.1", "1.1.1", "1.2", "2.0", "3.0.0", "3.0.10", "1:0.1"],
            &["6.1.arch1-1", "6.1.arch1-2", "6.1.arch2-1", "6.1.arch10-1"],
        ] {
            for (i, a) in list.iter().enumerate() {
                for (j, b) in list.iter().enumerate() {
                    assert_eq!(vercmp(a, b), i.cmp(&j), "{a} {b}");
                }
            }
        }
        for (a, b) in [("1.0-1", "1.0"), ("0:1.0", "1.0"), ("1.010", "1.10"), ("1.0-1", "1.0-01")] {
            assert_eq!(vercmp(a, b), Ordering::Equal, "{a} {b}");
        }
    }

    #[test]
    fn a_dependency_is_met_by_name_and_version() {
        let met = |dep: &str, name: &str, version: Option<&str>| Dep::parse(dep).met_by(name, version);
        assert!(met("cmake", "cmake", None) && !met("cmake", "make", None));
        assert!(met("cmake>=3", "cmake", Some("3.1-1")) && !met("cmake>=3", "cmake", Some("2.9-4")));
        assert!(met("a=1:2.0", "a", Some("1:2.0-7")) && !met("a=1:2.0", "a", Some("2.0-7")));
        assert!(met("a<2", "a", Some("1.9")) && !met("a<2", "a", Some("2")) && met("a<=2", "a", Some("2-5")));
        assert!(met("a>2-1", "a", Some("2-2")) && !met("a>2-1", "a", Some("2-1")));
        assert!(!met("libfoo.so=1", "libfoo.so", None), "provided without a version");
    }
}
