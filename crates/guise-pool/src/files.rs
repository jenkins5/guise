//! The files of a session: those it was handed to give to pages, and those its pages
//! downloaded. They are in a temporary directory that nobody else on the machine can
//! read, and that goes with the session.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use serde::Serialize;
use tempfile::NamedTempFile;
use tokio::io::AsyncWriteExt;

use crate::launcher::EphemeralDir;

/// Longest name a file system takes.
const LONGEST_NAME: usize = 255;

/// A file a session was handed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HandedFile {
    pub name: String,
    pub size: u64,
}

/// Why a file was not taken.
#[derive(Debug, thiserror::Error)]
pub enum FileError {
    #[error("`{0}` is not a file name: give a plain name, without a directory")]
    BadName(String),
    #[error(
        "the files of this session may take {0} bytes together, and there is no room for this one"
    )]
    NoRoom(u64),
    #[error("the session is closed")]
    Closed,
    #[error("the file could not be stored: {0}")]
    Io(#[from] std::io::Error),
}

/// Cheap to clone; every clone is the files of the same session.
#[derive(Clone)]
pub struct SessionFiles(Arc<Shared>);

struct Shared {
    /// How much the handed files may take together. The downloads get as much again.
    max_bytes: u64,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// Made when it is first needed.
    dir: Option<EphemeralDir>,
    closed: bool,
    handed: BTreeMap<String, u64>,
    /// What is on its way and has no name yet.
    arriving: u64,
}

impl State {
    fn sub_dir(&mut self, name: &str) -> Result<PathBuf, FileError> {
        if self.closed {
            return Err(FileError::Closed);
        }
        let root = match &mut self.dir {
            Some(root) => root,
            None => self.dir.insert(EphemeralDir::new(
                "guise-files-",
                "the files of a closed session",
            )?),
        };
        let dir = root.path().join(name);
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }
}

impl SessionFiles {
    pub(crate) fn new(max_bytes: u64) -> Self {
        Self(Arc::new(Shared {
            max_bytes,
            state: Mutex::default(),
        }))
    }

    pub fn max_bytes(&self) -> u64 {
        self.0.max_bytes
    }

    /// Where the browser is to put downloads.
    pub(crate) fn downloads(&self) -> Result<PathBuf, FileError> {
        self.lock().sub_dir("downloads")
    }

    /// Begins to take a file in. It is there under its name once it is
    /// [finished](IncomingFile::finish), in place of one that had the name before.
    pub fn receive(&self, name: &str) -> Result<IncomingFile, FileError> {
        if !is_plain_name(name) {
            return Err(FileError::BadName(name.to_string()));
        }
        let mut state = self.lock();
        let dir = state.sub_dir("handed")?;
        // Not among the others: a page is only ever given a file that is whole.
        let arriving = state.sub_dir("arriving")?;
        let temp = NamedTempFile::new_in(arriving)?;
        let file = tokio::fs::File::from_std(temp.reopen()?);
        Ok(IncomingFile {
            files: self.clone(),
            name: name.to_string(),
            path: dir.join(name),
            temp: Some(temp),
            file,
            size: 0,
        })
    }

    /// The files the session was handed, by name.
    pub fn handed(&self) -> Vec<HandedFile> {
        let state = self.lock();
        let file = |(name, size): (&String, &u64)| HandedFile {
            name: name.clone(),
            size: *size,
        };
        state.handed.iter().map(file).collect()
    }

    /// Where a handed file is.
    pub fn path_of(&self, name: &str) -> Option<PathBuf> {
        let state = self.lock();
        state.handed.get(name)?;
        Some(state.dir.as_ref()?.path().join("handed").join(name))
    }

    /// Removes a handed file. `false` if there is none of that name.
    pub fn remove(&self, name: &str) -> Result<bool, FileError> {
        let Some(path) = self.path_of(name) else {
            return Ok(false);
        };
        std::fs::remove_file(path)?;
        self.lock().handed.remove(name);
        Ok(true)
    }

    /// Removes everything, once the browser writes nothing here any more.
    pub(crate) async fn discard(&self) {
        let dir = {
            let mut state = self.lock();
            state.closed = true;
            state.handed.clear();
            state.dir.take()
        };
        if let Some(dir) = dir {
            dir.discard().await;
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// A file that is being handed to a session. Dropped before it is finished, it leaves
/// nothing behind.
pub struct IncomingFile {
    files: SessionFiles,
    name: String,
    path: PathBuf,
    temp: Option<NamedTempFile>,
    file: tokio::fs::File,
    size: u64,
}

impl IncomingFile {
    pub async fn write(&mut self, bytes: &[u8]) -> Result<(), FileError> {
        let more = bytes.len() as u64;
        {
            let mut state = self.files.lock();
            if state.closed {
                return Err(FileError::Closed);
            }
            // One it is to replace is still there until then.
            let taken: u64 = state.handed.values().sum::<u64>() + state.arriving;
            let max_bytes = self.files.max_bytes();
            if taken.saturating_add(more) > max_bytes {
                return Err(FileError::NoRoom(max_bytes));
            }
            state.arriving += more;
            self.size += more;
        }
        self.file.write_all(bytes).await?;
        Ok(())
    }

    pub async fn finish(mut self) -> Result<HandedFile, FileError> {
        self.file.flush().await?;
        let mut state = self.files.lock();
        if state.closed {
            return Err(FileError::Closed);
        }
        if let Some(temp) = self.temp.take() {
            temp.persist(&self.path).map_err(|err| err.error)?;
        }
        state.handed.insert(self.name.clone(), self.size);
        drop(state);
        Ok(HandedFile {
            name: self.name.clone(),
            size: self.size,
        })
    }
}

impl Drop for IncomingFile {
    fn drop(&mut self) {
        let size = self.size;
        let mut state = self.files.lock();
        state.arriving = state.arriving.saturating_sub(size);
    }
}

/// Whether a name is that of a file and nothing else: it becomes part of a path, and is
/// what a page is told the file is called.
fn is_plain_name(name: &str) -> bool {
    let reserved = |c: char| {
        matches!(c, '/' | '\\') || c.is_control() || cfg!(windows) && r#"<>:"|?*"#.contains(c)
    };
    !name.is_empty()
        && name.len() <= LONGEST_NAME
        && !matches!(name, "." | "..")
        && !name.contains(reserved)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn hand(files: &SessionFiles, name: &str, bytes: &[u8]) -> Result<HandedFile, FileError> {
        let mut incoming = files.receive(name)?;
        incoming.write(bytes).await?;
        incoming.finish().await
    }

    #[tokio::test]
    async fn files_are_kept_under_their_names_until_the_session_ends() {
        let files = SessionFiles::new(100);
        assert!(files.handed().is_empty());
        assert_eq!(files.path_of("a.txt"), None);

        hand(&files, "a.txt", b"one").await.unwrap();
        let path = files.path_of("a.txt").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"one");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let root = path.parent().unwrap().parent().unwrap();
            let mode = std::fs::metadata(root).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "others can look in");
        }
        // Another one of the same name takes its place.
        hand(&files, "a.txt", b"three").await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"three");
        assert_eq!(files.handed().len(), 1);
        assert_eq!(files.handed()[0].size, 5);

        assert!(files.remove("a.txt").unwrap());
        assert!(!files.remove("a.txt").unwrap());
        assert!(!path.exists());

        hand(&files, "b.txt", b"x").await.unwrap();
        let root = files.downloads().unwrap().parent().unwrap().to_path_buf();
        let late = files.receive("late").unwrap();
        files.discard().await;
        assert!(!root.exists());
        assert!(matches!(late.finish().await, Err(FileError::Closed)));
        assert!(matches!(files.receive("c"), Err(FileError::Closed)));
        assert!(!root.exists());
    }

    #[tokio::test]
    async fn there_is_only_so_much_room() {
        let files = SessionFiles::new(10);
        hand(&files, "a", &[0; 6]).await.unwrap();
        let mut one = files.receive("b").unwrap();
        one.write(&[0; 3]).await.unwrap();
        // What is still arriving counts.
        let mut two = files.receive("c").unwrap();
        assert!(matches!(
            two.write(&[0; 2]).await,
            Err(FileError::NoRoom(10))
        ));
        // One that was given up does not.
        drop(one);
        two.write(&[0; 4]).await.unwrap();
        two.finish().await.unwrap();
        assert_eq!(files.handed().len(), 2);
        assert!(hand(&files, "d", &[0; 1]).await.is_err());
        files.remove("a").unwrap();
        hand(&files, "d", &[0; 6]).await.unwrap();
        files.discard().await;
    }

    #[test]
    fn a_name_is_not_a_path() {
        for name in ["", ".", "..", "a/b", "../a", "/a", "a\\b", "a\nb", "a\0"] {
            assert!(!is_plain_name(name), "{name:?}");
        }
        assert!(!is_plain_name(&"a".repeat(256)));
        for name in ["a", ".a", "a..b", "résumé 2.pdf", "简历.pdf"] {
            assert!(is_plain_name(name), "{name:?}");
        }
    }
}
