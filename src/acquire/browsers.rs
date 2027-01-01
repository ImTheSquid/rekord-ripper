//! Browsers yt-dlp can take cookies from, as `cookies_from_browser` values.

use std::path::Path;

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
struct Browser {
    /// The `cookies_from_browser` value, or for a fork, the browser it reads as.
    name: &'static str,
    label: &'static str,
    /// App bundle names, without `.app`.
    apps: &'static [&'static str],
    /// Its folder under `~/Library/Application Support`; empty for Safari.
    profile: &'static str,
    /// A fork yt-dlp reads through `name` and an absolute profile path.
    fork: bool,
}

const fn browser(
    name: &'static str,
    label: &'static str,
    apps: &'static [&'static str],
    profile: &'static str,
) -> Browser {
    Browser {
        name,
        label,
        apps,
        profile,
        fork: false,
    }
}

const fn fork(
    name: &'static str,
    label: &'static str,
    apps: &'static [&'static str],
    profile: &'static str,
) -> Browser {
    Browser {
        name,
        label,
        apps,
        profile,
        fork: true,
    }
}

// Chromium forks that key their cookies under their own Keychain name, such as
// Helium and Arc, are left out: yt-dlp asks for "Chromium Safe Storage" and
// cannot decrypt them.
#[rustfmt::skip]
const BROWSERS: &[Browser] = &[
    browser("safari", "Safari", &["Safari"], ""),
    browser("chrome", "Chrome", &["Google Chrome"], "Google/Chrome"),
    browser("firefox", "Firefox", &["Firefox", "Firefox Nightly", "Firefox Developer Edition"], "Firefox"),
    browser("brave", "Brave", &["Brave Browser"], "BraveSoftware/Brave-Browser"),
    browser("edge", "Edge", &["Microsoft Edge"], "Microsoft Edge"),
    browser("chromium", "Chromium", &["Chromium"], "Chromium"),
    browser("opera", "Opera", &["Opera"], "com.operasoftware.Opera"),
    browser("vivaldi", "Vivaldi", &["Vivaldi"], "Vivaldi"),
    browser("whale", "Whale", &["Whale", "Naver Whale"], "Naver/Whale"),
    fork("firefox", "Zen", &["Zen", "Zen Browser"], "zen"),
    fork("firefox", "LibreWolf", &["LibreWolf"], "librewolf"),
];

/// `(value, label)` for each browser installed with a profile, after "None".
pub fn installed() -> Vec<(String, String)> {
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) {
        return installed_in(&home, Path::new("/Applications"));
    }
    #[cfg(target_os = "windows")]
    if let (Some(local), Some(roaming)) = (
        std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from),
        std::env::var_os("APPDATA").map(std::path::PathBuf::from),
    ) {
        return installed_windows(&local, &roaming);
    }
    none()
        .chain(
            BROWSERS
                .iter()
                .filter(|b| !b.fork && (cfg!(target_os = "macos") || b.name != "safari"))
                .map(|b| (b.name.into(), b.label.into())),
        )
        .collect()
}

#[cfg(any(target_os = "windows", test))]
struct WinBrowser {
    name: &'static str,
    label: &'static str,
    /// Relative to `%APPDATA%` when `roaming` is true, else `%LOCALAPPDATA%`.
    profile: &'static str,
    roaming: bool,
    fork: bool,
}

#[cfg(any(target_os = "windows", test))]
const WIN_BROWSERS: &[WinBrowser] = &[
    WinBrowser {
        name: "chrome",
        label: "Chrome",
        profile: "Google/Chrome/User Data",
        roaming: false,
        fork: false,
    },
    WinBrowser {
        name: "edge",
        label: "Edge",
        profile: "Microsoft/Edge/User Data",
        roaming: false,
        fork: false,
    },
    WinBrowser {
        name: "firefox",
        label: "Firefox",
        profile: "Mozilla/Firefox/Profiles",
        roaming: true,
        fork: false,
    },
    WinBrowser {
        name: "brave",
        label: "Brave",
        profile: "BraveSoftware/Brave-Browser/User Data",
        roaming: false,
        fork: false,
    },
    WinBrowser {
        name: "chromium",
        label: "Chromium",
        profile: "Chromium/User Data",
        roaming: false,
        fork: false,
    },
    WinBrowser {
        name: "opera",
        label: "Opera",
        profile: "Opera Software",
        roaming: true,
        fork: false,
    },
    WinBrowser {
        name: "vivaldi",
        label: "Vivaldi",
        profile: "Vivaldi/User Data",
        roaming: false,
        fork: false,
    },
    WinBrowser {
        name: "whale",
        label: "Whale",
        profile: "Naver/Naver Whale/User Data",
        roaming: false,
        fork: false,
    },
    WinBrowser {
        name: "firefox",
        label: "Zen",
        profile: "zen/Profiles",
        roaming: true,
        fork: true,
    },
    WinBrowser {
        name: "firefox",
        label: "LibreWolf",
        profile: "librewolf/Profiles",
        roaming: true,
        fork: true,
    },
];

#[cfg(any(target_os = "windows", test))]
fn installed_windows(local: &Path, roaming: &Path) -> Vec<(String, String)> {
    let found = WIN_BROWSERS.iter().filter_map(|b| {
        let base = if b.roaming { roaming } else { local };
        let profile = base.join(b.profile);
        if !profile.is_dir() {
            return None;
        }
        let value = if b.fork {
            format!("{}:{}", b.name, profile.display())
        } else {
            b.name.into()
        };
        Some((value, b.label.into()))
    });
    none().chain(found).collect()
}

fn none() -> impl Iterator<Item = (String, String)> {
    std::iter::once((String::new(), "None".into()))
}

#[cfg(any(target_os = "macos", test))]
fn installed_in(home: &Path, applications: &Path) -> Vec<(String, String)> {
    let support = home.join("Library/Application Support");
    let app = |name: &str| {
        let bundle = format!("{name}.app");
        applications.join(&bundle).exists() || home.join("Applications").join(&bundle).exists()
    };
    let found = BROWSERS.iter().filter_map(|b| {
        if !b.apps.iter().any(|a| app(a)) {
            return None;
        }
        let profile = support.join(b.profile);
        if !b.profile.is_empty() && !profile.is_dir() {
            return None;
        }
        let value = if b.fork {
            format!("{}:{}", b.name, profile.display())
        } else {
            b.name.into()
        };
        Some((value, b.label.into()))
    });
    none().chain(found).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_browsers_with_an_app_and_a_profile_are_offered() {
        let root = std::env::temp_dir().join(format!("rr-browsers-{}", uuid::Uuid::new_v4()));
        let apps = root.join("Applications");
        let support = root.join("home").join("Library/Application Support");
        for dir in [
            apps.join("Safari.app"),
            apps.join("Firefox.app"),
            apps.join("Zen Browser.app"),
            // An app with no profile yet, and a profile left by a removed app.
            apps.join("Google Chrome.app"),
            support.join("BraveSoftware/Brave-Browser"),
            support.join("Firefox"),
            support.join("zen"),
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let got = installed_in(&root.join("home"), &apps);
        let zen = format!("firefox:{}", support.join("zen").display());
        let want: Vec<(String, String)> = [
            ("", "None"),
            ("safari", "Safari"),
            ("firefox", "Firefox"),
            (zen.as_str(), "Zen"),
        ]
        .iter()
        .map(|(v, l)| (v.to_string(), l.to_string()))
        .collect();
        assert_eq!(got, want);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn windows_browsers_detect_profiles_and_omit_safari() {
        let root = std::env::temp_dir().join(format!("rr-win-browsers-{}", uuid::Uuid::new_v4()));
        let local = root.join("Local");
        let roaming = root.join("Roaming");
        for dir in [
            local.join("Microsoft/Edge/User Data"),
            roaming.join("Mozilla/Firefox/Profiles"),
            roaming.join("zen/Profiles"),
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let got = installed_windows(&local, &roaming);
        let zen = format!("firefox:{}", roaming.join("zen/Profiles").display());
        let want: Vec<(String, String)> = [
            ("", "None"),
            ("edge", "Edge"),
            ("firefox", "Firefox"),
            (zen.as_str(), "Zen"),
        ]
        .iter()
        .map(|(v, l)| (v.to_string(), l.to_string()))
        .collect();
        assert_eq!(got, want);
        std::fs::remove_dir_all(root).unwrap();
    }
}
