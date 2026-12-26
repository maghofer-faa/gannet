//! Names that one program of the user's session holds, so that others can see
//! that it runs: files that are locked. Linux gives a lock back when its
//! program ends, however it ends.

use std::fs::{File, TryLockError};
use std::io;
use std::path::PathBuf;

/// A name that is held for as long as this lives.
#[derive(Debug)]
pub struct Mark(#[expect(dead_code, reason = "keeps the lock")] File);

impl Mark {
    /// Hold `name`, whoever else does. Also says whether anyone did before.
    pub fn hold(name: &str) -> io::Result<(Self, bool)> {
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(place(name))?;
        let before = is_locked(&file);
        file.lock_shared()?;
        Ok((Self(file), before))
    }
}

/// Whether a program of this session holds `name`.
pub fn held(name: &str) -> bool {
    File::open(place(name)).is_ok_and(|file| is_locked(&file))
}

/// Whether another program has `file` locked. A lock taken to find out goes
/// again with `file`, or for a weaker one.
fn is_locked(file: &File) -> bool {
    matches!(file.try_lock(), Err(TryLockError::WouldBlock))
}

/// Where the agent's socket is as well.
fn place(name: &str) -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        return PathBuf::from(dir).join(format!("{name}.lock"));
    }
    let user = std::env::var("USER").unwrap_or_else(|_| "user".into());
    std::env::temp_dir().join(format!("{name}-{user}.lock"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_held_until_the_last_one_lets_go() {
        let name = format!("gannet-test-{}", std::process::id());
        assert!(!held(&name));
        let (first, before) = Mark::hold(&name).unwrap();
        assert!(!before);
        let (second, before) = Mark::hold(&name).unwrap();
        assert!(before);
        drop(first);
        assert!(held(&name));
        drop(second);
        assert!(!held(&name));
        std::fs::remove_file(place(&name)).unwrap();
    }
}
