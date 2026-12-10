use std::ffi::OsString;
use std::path::PathBuf;

pub(crate) fn config_dir() -> Option<PathBuf> {
    config_dir_with(|name| std::env::var_os(name))
}

pub(crate) fn cache_dir() -> Option<PathBuf> {
    cache_dir_with(|name| std::env::var_os(name))
}

fn config_dir_with(env: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    resolve_with(env, "XDG_CONFIG_HOME", "APPDATA", ".config")
}

fn cache_dir_with(env: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    resolve_with(env, "XDG_CACHE_HOME", "LOCALAPPDATA", ".cache")
}

fn resolve_with(
    env: impl Fn(&str) -> Option<OsString>,
    xdg: &str,
    appdata: &str,
    home_subdir: &str,
) -> Option<PathBuf> {
    let non_empty = |name| env(name).filter(|value| !value.is_empty());
    let base = non_empty(xdg)
        .or_else(|| non_empty(appdata))
        .map(PathBuf::from)
        .or_else(|| {
            let home = non_empty("HOME");
            #[cfg(windows)]
            let home = home.or_else(|| non_empty("USERPROFILE"));
            home.map(|home| PathBuf::from(home).join(home_subdir))
        })?;
    Some(base.join("prowl"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_first_non_empty_base() {
        let xdg = [
            ("XDG_CONFIG_HOME", "/xdg-config"),
            ("XDG_CACHE_HOME", "/xdg-cache"),
        ];
        let appdata = [("APPDATA", "/appdata"), ("LOCALAPPDATA", "/localappdata")];
        let home = [("HOME", "/home"), ("USERPROFILE", "/profile")];
        let empty_xdg = [("XDG_CONFIG_HOME", ""), ("XDG_CACHE_HOME", "")];
        let empty_appdata = [("APPDATA", ""), ("LOCALAPPDATA", "")];
        let empty_home = [("HOME", "")];

        for (vars, config, cache) in [
            (
                [&xdg[..], &appdata, &home].concat(),
                Some("/xdg-config/prowl"),
                Some("/xdg-cache/prowl"),
            ),
            (
                [&empty_xdg[..], &appdata, &home].concat(),
                Some("/appdata/prowl"),
                Some("/localappdata/prowl"),
            ),
            (
                [&empty_xdg[..], &empty_appdata, &home].concat(),
                Some("/home/.config/prowl"),
                Some("/home/.cache/prowl"),
            ),
            (
                home.to_vec(),
                Some("/home/.config/prowl"),
                Some("/home/.cache/prowl"),
            ),
            (
                [&empty_xdg[..], &empty_appdata, &empty_home].concat(),
                None,
                None,
            ),
            (vec![], None, None),
        ] {
            let env = |name: &str| {
                vars.iter()
                    .find(|&&(key, _)| key == name)
                    .map(|&(_, value)| OsString::from(value))
            };
            let expected_config = config.map(PathBuf::from);
            let expected_cache = cache.map(PathBuf::from);
            assert_eq!(config_dir_with(env), expected_config, "config: {vars:?}");
            assert_eq!(cache_dir_with(env), expected_cache, "cache: {vars:?}");
        }
    }

    #[test]
    fn userprofile_is_a_windows_only_fallback() {
        for (vars, has_profile) in [
            (vec![("USERPROFILE", "/profile")], true),
            (
                vec![
                    ("XDG_CONFIG_HOME", ""),
                    ("XDG_CACHE_HOME", ""),
                    ("APPDATA", ""),
                    ("LOCALAPPDATA", ""),
                    ("HOME", ""),
                    ("USERPROFILE", "/profile"),
                ],
                true,
            ),
            (vec![("USERPROFILE", "")], false),
            (vec![("HOME", ""), ("USERPROFILE", "")], false),
        ] {
            let env = |name: &str| {
                vars.iter()
                    .find(|&&(key, _)| key == name)
                    .map(|&(_, value)| OsString::from(value))
            };
            let profile = (cfg!(windows) && has_profile).then(|| PathBuf::from("/profile"));
            assert_eq!(
                config_dir_with(env),
                profile
                    .as_ref()
                    .map(|path| path.join(".config").join("prowl")),
                "config: {vars:?}"
            );
            assert_eq!(
                cache_dir_with(env),
                profile
                    .as_ref()
                    .map(|path| path.join(".cache").join("prowl")),
                "cache: {vars:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn preserves_non_utf8_paths() {
        use std::os::unix::ffi::OsStringExt;

        let path = OsString::from_vec(b"/home/\xff".to_vec());
        let env = |name: &str| (name == "HOME").then(|| path.clone());
        let home = PathBuf::from(&path);
        assert_eq!(config_dir_with(env), Some(home.join(".config/prowl")));
        assert_eq!(cache_dir_with(env), Some(home.join(".cache/prowl")));
    }
}
