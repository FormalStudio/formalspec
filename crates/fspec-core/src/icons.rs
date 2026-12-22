//! Icon theme caches.

use std::fs::{self, File};
use std::path::Path;
use std::time::{Duration, SystemTime};

/// GTK and GNOME Shell read a theme's `icon-theme.cache` instead of its directories while the cache
/// is no older than the theme directory, in whole seconds, and an icon written further down leaves
/// that directory's time as it was. Stamping the directory of the theme `path` sits in past its
/// cache makes them look again. A theme that cannot be stamped only shows the old icons, so it
/// fails nothing.
pub fn outdate_cache(path: &Path) {
    let theme = path.ancestors().skip(1).find(|d| d.parent().is_some_and(|p| p.ends_with("icons")));
    let Some(dir) = theme else { return };
    if let Ok(cached) = fs::metadata(dir.join("icon-theme.cache")).and_then(|m| m.modified()) {
        let newer = SystemTime::now().max(cached + Duration::from_secs(1));
        let _ = File::open(dir).and_then(|d| d.set_modified(newer));
    }
}
