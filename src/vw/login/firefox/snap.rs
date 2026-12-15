use rustix::fs::{Access, access};
use std::{
    env,
    ffi::OsStr,
    fs,
    io::{self, Read},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

const MAX_WRAPPER_BYTES: u64 = 16 * 1024;

pub(super) fn profile_root(program: &OsStr) -> io::Result<Option<PathBuf>> {
    let path = env::var_os("PATH").unwrap_or_else(|| "/bin:/usr/bin".into());
    let Some(launcher) = resolve_launcher(program, env::split_paths(&path)) else {
        return Ok(None);
    };
    if !is_snap_launcher(&launcher) {
        return Ok(None);
    }

    // The Snap has its own /tmp; its common data directory is visible to both processes.
    let home = env::home_dir()
        .filter(|home| home.is_absolute())
        .ok_or_else(|| {
            io::Error::other(
                "Could not find the home directory for the Firefox Snap sign-in profile.",
            )
        })?;
    common_directory(&home).map(Some)
}

fn resolve_launcher(program: &OsStr, paths: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    if program.as_bytes().contains(&b'/') {
        return Some(program.into());
    }
    // A bare VW_BROWSER name is resolved by exec, which skips non-executable files.
    paths
        .into_iter()
        .map(|directory| directory.join(program))
        .find(|candidate| candidate.is_file() && access(candidate, Access::EXEC_OK).is_ok())
}

fn is_snap_launcher(launcher: &Path) -> bool {
    let Ok(path) = launcher.canonicalize() else {
        return false;
    };
    // The snap command can itself be a symlink to snapd.
    if ["/usr/bin/snap", "/bin/snap"].into_iter().any(|snap| {
        Path::new(snap)
            .canonicalize()
            .is_ok_and(|target| path == target)
    }) {
        return true;
    }

    // Ubuntu's /usr/bin/firefox is a shell wrapper, not a symlink to snap.
    if !path
        .metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.len() <= MAX_WRAPPER_BYTES)
    {
        return false;
    }
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    let mut script = String::new();
    file.take(MAX_WRAPPER_BYTES)
        .read_to_string(&mut script)
        .is_ok()
        && script.starts_with("#!")
        && script.lines().any(|line| {
            matches!(
                line.trim(),
                r#"exec /snap/bin/firefox "$@""#
                    | r#"exec /var/lib/snapd/snap/bin/firefox "$@""#
                    | r#"exec /usr/bin/snap run firefox "$@""#
                    | r#"exec snap run firefox "$@""#
            )
        })
}

fn common_directory(home: &Path) -> io::Result<PathBuf> {
    let root = home.join("snap/firefox/common");
    fs::create_dir_all(&root).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("Could not prepare the Firefox Snap profile directory (~/snap/firefox/common): {error}"),
        )
    })?;
    Ok(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vw::login::unix::login_profile;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn detects_ubuntu_snap_wrapper_but_not_native_firefox() {
        let directory = tempfile::tempdir().unwrap();
        let launcher = directory.path().join("firefox");
        fs::write(&launcher, "#!/bin/sh\nexec /snap/bin/firefox \"$@\"\n").unwrap();
        assert!(is_snap_launcher(&launcher));

        fs::write(
            &launcher,
            "#!/bin/sh\n# exec /snap/bin/firefox \"$@\"\nexec /usr/lib/firefox/firefox \"$@\"\n",
        )
        .unwrap();
        assert!(!is_snap_launcher(&launcher));
    }

    #[test]
    fn resolves_bare_browser_override_to_an_executable() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        fs::write(first.path().join("firefox"), "").unwrap();
        let launcher = second.path().join("firefox");
        fs::write(&launcher, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();

        assert_eq!(
            resolve_launcher(
                OsStr::new("firefox"),
                [first.path().to_owned(), second.path().to_owned()]
            ),
            Some(launcher)
        );
    }

    #[test]
    fn snap_profile_is_private_and_only_the_temporary_directory_is_removed() {
        let home = tempfile::tempdir().unwrap();
        let root = common_directory(home.path()).unwrap();
        assert_eq!(root, home.path().join("snap/firefox/common"));

        let (profile, completion_url) = login_profile(Some(&root)).unwrap();
        let path = profile.path().to_owned();
        assert_eq!(path.parent(), Some(root.as_path()));
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        let page = reqwest::Url::parse(&completion_url)
            .unwrap()
            .to_file_path()
            .unwrap();
        assert_eq!(page, path.join("login.html"));
        assert!(page.is_file());

        profile.close().unwrap();
        assert!(!path.exists());
        assert!(root.is_dir());
    }
}
