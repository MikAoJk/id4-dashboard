use super::portal::PortalError;
use axum::http::{HeaderValue, StatusCode};
use std::{
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

pub const COOKIE_FILE: &str = "/tmp/id4/vw-connect-no.cookie";

#[derive(Clone)]
pub struct SessionStore {
    inner: Arc<Storage>,
}

struct Storage {
    directory: PathBuf,
    access: Mutex<()>,
    #[cfg(test)]
    _temporary: Option<tempfile::TempDir>,
}

impl SessionStore {
    pub fn new() -> Self {
        Self::at(Path::new(COOKIE_FILE).parent().unwrap().to_owned())
    }

    fn at(directory: PathBuf) -> Self {
        Self {
            inner: Arc::new(Storage {
                directory,
                access: Mutex::new(()),
                #[cfg(test)]
                _temporary: None,
            }),
        }
    }

    pub async fn load(&self) -> Result<Option<HeaderValue>, PortalError> {
        self.access(file::load).await
    }

    pub async fn save(&self, cookie: &HeaderValue) -> io::Result<()> {
        let cookie = cookie.clone();
        self.access(move |directory| file::persist(directory, &cookie))
            .await
            .map_err(|error| io::Error::other(error.message))
    }

    async fn access<T: Send + 'static>(
        &self,
        action: impl FnOnce(&Path) -> Result<T, PortalError> + Send + 'static,
    ) -> Result<T, PortalError> {
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            let _access = inner.access.lock().map_err(|_| storage_task_error())?;
            action(&inner.directory)
        })
        .await
        .map_err(|_| storage_task_error())?
    }

    #[cfg(test)]
    pub fn fixture() -> Self {
        let directory = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))
                .unwrap();
        }
        Self {
            inner: Arc::new(Storage {
                directory: directory.path().to_owned(),
                access: Mutex::new(()),
                _temporary: Some(directory),
            }),
        }
    }
}

fn storage_error() -> PortalError {
    PortalError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "session_file_error",
        "Kan ikke lese eller lagre VW-økten i /tmp/id4/vw-connect-no.cookie. Kontroller filtilgangen og ledig plass.",
    )
}

#[cfg(unix)]
fn file_error(error: io::Error) -> PortalError {
    eprintln!("VW session file access failed: {:?}.", error.kind());
    storage_error()
}

fn storage_task_error() -> PortalError {
    eprintln!("VW session storage task stopped unexpectedly.");
    storage_error()
}

#[cfg(unix)]
mod file {
    use super::*;
    use crate::parse_cookie;
    use rustix::{
        fs::{self, AtFlags, Mode, OFlags},
        io::Errno,
        process::geteuid,
    };
    use std::{
        fs::File,
        io::{Read, Write},
        os::unix::fs::MetadataExt,
    };
    use uuid::Uuid;

    fn cookie_name() -> &'static std::ffi::OsStr {
        Path::new(COOKIE_FILE).file_name().unwrap()
    }

    fn unsafe_storage() -> PortalError {
        eprintln!("VW session storage rejected an unsafe file or directory.");
        PortalError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "unsafe_session_file",
            "Øktmappen og øktfilen i /tmp/id4 må eies av din bruker og være private (chmod 700 på mappen, chmod 600 på filen). Symbolske lenker, hardlenker og mapper som øktfil avvises.",
        )
    }

    fn open_error(error: Errno) -> PortalError {
        match error {
            Errno::LOOP | Errno::NOTDIR => unsafe_storage(),
            _ => file_error(error.into()),
        }
    }

    fn open_directory(path: &Path, create: bool) -> Result<Option<File>, PortalError> {
        if create {
            match fs::mkdir(path, Mode::from_bits_truncate(0o700)) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(error) => return Err(file_error(error.into())),
            }
        }
        let directory = match fs::open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(descriptor) => File::from(descriptor),
            Err(Errno::NOENT) if !create => return Ok(None),
            Err(error) => return Err(open_error(error)),
        };
        let metadata = directory.metadata().map_err(file_error)?;
        if metadata.uid() != geteuid().as_raw() || metadata.mode() & 0o777 != 0o700 {
            return Err(unsafe_storage());
        }
        Ok(Some(directory))
    }

    fn open_cookie(directory: &File) -> Result<Option<File>, PortalError> {
        let file = match fs::openat(
            directory,
            cookie_name(),
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(descriptor) => File::from(descriptor),
            Err(Errno::NOENT) => return Ok(None),
            Err(error) => return Err(open_error(error)),
        };
        let metadata = file.metadata().map_err(file_error)?;
        if !metadata.is_file()
            || metadata.uid() != geteuid().as_raw()
            || metadata.mode() & 0o777 != 0o600
            || metadata.nlink() > 1
        {
            return Err(unsafe_storage());
        }
        Ok(Some(file))
    }

    pub fn load(path: &Path) -> Result<Option<HeaderValue>, PortalError> {
        let Some(directory) = open_directory(path, false)? else {
            return Ok(None);
        };
        let Some(file) = open_cookie(&directory)? else {
            return Ok(None);
        };
        if file.metadata().map_err(file_error)?.len() > 32_768 {
            return Err(crate::invalid_cookie());
        }
        let mut text = String::new();
        if let Err(error) = file.take(32_769).read_to_string(&mut text) {
            return Err(if error.kind() == io::ErrorKind::InvalidData {
                crate::invalid_cookie()
            } else {
                file_error(error)
            });
        }
        parse_cookie(&text).map(Some)
    }

    pub fn persist(path: &Path, cookie: &HeaderValue) -> Result<(), PortalError> {
        let text = cookie.to_str().map_err(|_| crate::invalid_cookie())?;
        parse_cookie(text)?;
        let directory = open_directory(path, true)?.ok_or_else(storage_task_error)?;
        let _existing = open_cookie(&directory)?;
        let temporary = format!(".session-{}.tmp", Uuid::new_v4().simple());
        let mode = Mode::from_bits_truncate(0o600);
        let descriptor = fs::openat(
            &directory,
            temporary.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            mode,
        )
        .map_err(|error| file_error(error.into()))?;
        let mut file = File::from(descriptor);
        let result = (|| {
            fs::fchmod(&file, mode).map_err(|error| file_error(error.into()))?;
            file.write_all(text.as_bytes()).map_err(file_error)?;
            file.sync_all().map_err(file_error)?;
            fs::renameat(&directory, temporary.as_str(), &directory, cookie_name())
                .map_err(|error| file_error(error.into()))?;
            directory.sync_all().map_err(file_error)
        })();
        if result.is_err() {
            match fs::unlinkat(&directory, temporary.as_str(), AtFlags::empty()) {
                Ok(()) | Err(Errno::NOENT) => {}
                Err(error) => eprintln!(
                    "Could not remove temporary VW session file: {:?}.",
                    io::Error::from(error).kind()
                ),
            }
        }
        result
    }
}

#[cfg(not(unix))]
mod file {
    use super::*;

    fn unsupported() -> PortalError {
        eprintln!("VW temporary session storage requires Linux or macOS.");
        PortalError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "session_file_error",
            "Øktlagring i /tmp/id4 krever Linux eller macOS.",
        )
    }

    pub fn load(_: &Path) -> Result<Option<HeaderValue>, PortalError> {
        Err(unsupported())
    }

    pub fn persist(_: &Path, _: &HeaderValue) -> Result<(), PortalError> {
        Err(unsupported())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::parse_cookie;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    fn cookie_path(sessions: &SessionStore) -> PathBuf {
        sessions
            .inner
            .directory
            .join(Path::new(COOKIE_FILE).file_name().unwrap())
    }

    #[test]
    fn production_storage_is_fixed_under_tmp_id4() {
        let sessions = SessionStore::new();
        assert_eq!(cookie_path(&sessions), Path::new(COOKIE_FILE));
        assert_eq!(sessions.inner.directory, Path::new("/tmp/id4"));
    }

    #[tokio::test]
    async fn file_sessions_are_sensitive_persistent_and_rotatable() {
        let sessions = SessionStore::fixture();
        assert!(sessions.load().await.unwrap().is_none());
        let cookie = parse_cookie("vw.session=fixture; csrf_token=token").unwrap();
        sessions.save(&cookie).await.unwrap();
        let restarted = SessionStore::at(sessions.inner.directory.clone());
        let loaded = restarted.load().await.unwrap().unwrap();
        assert_eq!(loaded, cookie);
        assert!(loaded.is_sensitive());
        let path = cookie_path(&sessions);
        assert_eq!(std::fs::read(&path).unwrap(), cookie.as_bytes());
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(&sessions.inner.directory)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        let inode = std::fs::metadata(&path).unwrap().ino();
        let rotated = parse_cookie("vw.session=rotated; csrf_token=new").unwrap();
        sessions.clone().save(&rotated).await.unwrap();
        assert_eq!(restarted.load().await.unwrap().unwrap(), rotated);
        assert_ne!(std::fs::metadata(&path).unwrap().ino(), inode);
        assert_eq!(
            std::fs::read_dir(&sessions.inner.directory)
                .unwrap()
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn missing_storage_requires_login_and_is_created_only_when_saving() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("id4");
        let sessions = SessionStore::at(path.clone());
        assert!(sessions.load().await.unwrap().is_none());
        assert!(!path.exists());
        let cookie = parse_cookie("vw.session=fixture; csrf_token=token").unwrap();
        sessions.save(&cookie).await.unwrap();
        assert_eq!(sessions.load().await.unwrap().unwrap(), cookie);
        std::fs::remove_file(cookie_path(&sessions)).unwrap();
        assert!(sessions.load().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn insecure_file_and_directory_permissions_are_rejected_without_overwriting() {
        let sessions = SessionStore::fixture();
        let cookie = parse_cookie("vw.session=fixture; csrf_token=token").unwrap();
        sessions.save(&cookie).await.unwrap();
        let path = cookie_path(&sessions);
        for (target, permissions, restored) in [
            (&path, 0o644, 0o600),
            (&sessions.inner.directory, 0o755, 0o700),
        ] {
            std::fs::set_permissions(target, std::fs::Permissions::from_mode(permissions)).unwrap();
            assert_eq!(
                sessions.load().await.unwrap_err().code,
                "unsafe_session_file"
            );
            let rotated = parse_cookie("vw.session=rotated").unwrap();
            assert!(sessions.save(&rotated).await.is_err());
            assert_eq!(std::fs::read(&path).unwrap(), cookie.as_bytes());
            std::fs::set_permissions(target, std::fs::Permissions::from_mode(restored)).unwrap();
        }
        assert_eq!(sessions.load().await.unwrap().unwrap(), cookie);
    }

    #[tokio::test]
    async fn symlinked_files_and_directories_never_read_or_change_their_targets() {
        let target = SessionStore::fixture();
        let cookie = parse_cookie("vw.session=fixture; csrf_token=token").unwrap();
        target.save(&cookie).await.unwrap();
        let directory = tempfile::tempdir().unwrap();
        let link = directory.path().join("id4");
        symlink(&target.inner.directory, &link).unwrap();
        let linked_directory = SessionStore::at(link.clone());
        assert_eq!(
            linked_directory.load().await.unwrap_err().code,
            "unsafe_session_file"
        );
        let rotated = parse_cookie("vw.session=rotated").unwrap();
        assert!(linked_directory.save(&rotated).await.is_err());
        assert!(std::fs::symlink_metadata(link).unwrap().is_symlink());
        assert_eq!(target.load().await.unwrap().unwrap(), cookie);

        let linked_file = SessionStore::fixture();
        let path = cookie_path(&linked_file);
        symlink(cookie_path(&target), &path).unwrap();
        assert_eq!(
            linked_file.load().await.unwrap_err().code,
            "unsafe_session_file"
        );
        assert!(linked_file.save(&rotated).await.is_err());
        assert!(std::fs::symlink_metadata(path).unwrap().is_symlink());
        assert_eq!(target.load().await.unwrap().unwrap(), cookie);
    }

    #[tokio::test]
    async fn hardlinks_directories_and_fifos_are_rejected_as_cookie_files() {
        let sessions = SessionStore::fixture();
        let cookie = parse_cookie("vw.session=fixture; csrf_token=token").unwrap();
        sessions.save(&cookie).await.unwrap();
        let path = cookie_path(&sessions);
        let link = sessions.inner.directory.join("linked.cookie");
        std::fs::hard_link(&path, &link).unwrap();
        assert_eq!(
            sessions.load().await.unwrap_err().code,
            "unsafe_session_file"
        );
        assert!(sessions.save(&cookie).await.is_err());
        assert_eq!(std::fs::read(&link).unwrap(), cookie.as_bytes());
        std::fs::remove_file(link).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert_eq!(
            sessions.load().await.unwrap_err().code,
            "unsafe_session_file"
        );
        assert!(sessions.save(&cookie).await.is_err());
        assert!(path.is_dir());
        std::fs::remove_dir(&path).unwrap();
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &path,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_bits_truncate(0o600),
            0,
        )
        .unwrap();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(1), sessions.load())
                .await
                .unwrap()
                .unwrap_err()
                .code,
            "unsafe_session_file"
        );
        assert!(sessions.save(&cookie).await.is_err());
    }

    #[tokio::test]
    async fn invalid_and_oversized_cookie_files_are_redacted_and_can_be_replaced_by_login() {
        let sessions = SessionStore::fixture();
        let cookie = parse_cookie("vw.session=fixture; csrf_token=token").unwrap();
        sessions.save(&cookie).await.unwrap();
        let path = cookie_path(&sessions);
        for contents in [
            Vec::new(),
            b"private-details".to_vec(),
            vec![0xff],
            vec![b'a'; 32_769],
        ] {
            std::fs::write(&path, &contents).unwrap();
            let error = sessions.load().await.unwrap_err();
            assert_eq!(error.code, "invalid_session");
            assert!(!error.message.contains("private-details"));
            sessions.save(&cookie).await.unwrap();
            assert_eq!(sessions.load().await.unwrap().unwrap(), cookie);
        }
        let invalid = HeaderValue::from_static("private-details");
        let error = sessions.save(&invalid).await.unwrap_err();
        assert!(!error.to_string().contains("private-details"));
        assert_eq!(sessions.load().await.unwrap().unwrap(), cookie);
    }

    #[tokio::test]
    async fn storage_failures_are_explicit_redacted_and_do_not_create_other_directories() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("private-details");
        let sessions = SessionStore::at(missing.join("id4"));
        let cookie = parse_cookie("vw.session=fixture; csrf_token=token").unwrap();
        let error = sessions.save(&cookie).await.unwrap_err();
        assert!(!error.to_string().contains("private-details"));
        assert!(!missing.exists());
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
        assert_eq!(
            sessions
                .access::<()>(|_| Err(file_error(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "private-details",
                ))))
                .await
                .unwrap_err()
                .code,
            "session_file_error"
        );
    }

    #[tokio::test]
    async fn concurrent_writes_and_reads_only_observe_complete_private_sessions() {
        let sessions = SessionStore::fixture();
        let cookies: Vec<_> = (0..8)
            .map(|index| {
                parse_cookie(&format!("vw.session=fixture-{index}; csrf_token=token")).unwrap()
            })
            .collect();
        let writes: Vec<_> = cookies
            .iter()
            .cloned()
            .map(|cookie| {
                let directory = sessions.inner.directory.clone();
                let expected = cookies.clone();
                tokio::spawn(async move {
                    let sessions = SessionStore::at(directory);
                    for _ in 0..4 {
                        sessions.save(&cookie).await.unwrap();
                        let loaded = sessions.load().await.unwrap().unwrap();
                        assert!(loaded.is_sensitive());
                        assert!(expected.contains(&loaded));
                    }
                })
            })
            .collect();
        for write in writes {
            write.await.unwrap();
        }
        let loaded = sessions.load().await.unwrap().unwrap();
        assert!(cookies.contains(&loaded));
        assert_eq!(
            std::fs::read(cookie_path(&sessions)).unwrap(),
            loaded.as_bytes()
        );
        assert_eq!(
            std::fs::metadata(cookie_path(&sessions))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::read_dir(&sessions.inner.directory)
                .unwrap()
                .count(),
            1
        );
    }
}
