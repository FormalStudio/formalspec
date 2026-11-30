fn main() {
    let rev = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .or_else(|| {
            let root = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR")?);
            std::fs::read_to_string(root.join(".git/HEAD"))
                .or_else(|_| std::fs::read_to_string(root.join(".git/FETCH_HEAD")))
                .ok()
                .and_then(|s| s.split_whitespace().next().map(str::to_string))
        })
        .filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .unwrap_or_else(|| "unknown".into());
    println!("cargo:rustc-env=FSPEC_ENGINE_REV={rev}");
}
