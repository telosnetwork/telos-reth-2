use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
};

/// Size-based rotation with the same numbered backups as the previous appender.
pub(super) struct FileWriter {
    path: PathBuf,
    writer: Option<BufWriter<File>>,
    size: u64,
    max_size: u64,
    backups: usize,
}

impl FileWriter {
    pub(super) fn new(path: PathBuf, max_size: u64, backups: usize) -> io::Result<Self> {
        let mut this = Self { path, writer: None, size: 0, max_size, backups: backups.max(1) };
        this.open()?;
        Ok(this)
    }

    fn open(&mut self) -> io::Result<()> {
        let file = OpenOptions::new().append(true).create(true).open(&self.path)?;
        self.size = file.metadata()?.len();
        self.writer = Some(BufWriter::new(file));
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.flush()?;
        // Close before renaming so rotation also works on Windows.
        self.writer.take();
        let result = (|| {
            ignore_missing(fs::remove_file(numbered_path(&self.path, self.backups)))?;
            for n in (1..self.backups).rev() {
                ignore_missing(fs::rename(
                    numbered_path(&self.path, n),
                    numbered_path(&self.path, n + 1),
                ))?;
            }
            fs::rename(&self.path, numbered_path(&self.path, 1))
        })();
        self.open()?;
        result
    }
}

impl Write for FileWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.writer.is_none() {
            self.open()?;
        }
        if self.size >= self.max_size {
            if let Err(err) = self.rotate() {
                eprintln!("Failed to rotate log {:?}: {err}", self.path);
            }
        }
        let writer =
            self.writer.as_mut().ok_or_else(|| io::Error::other("log writer unavailable"))?;
        writer.write_all(buf)?;
        self.size = self.size.saturating_add(buf.len() as u64);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.as_mut().map_or(Ok(()), Write::flush)
    }
}

fn numbered_path(path: &Path, n: usize) -> PathBuf {
    let mut numbered = path.as_os_str().to_os_string();
    numbered.push(format!(".{n}"));
    numbered.into()
}

fn ignore_missing(result: io::Result<()>) -> io::Result<()> {
    result.or_else(|err| if err.kind() == io::ErrorKind::NotFound { Ok(()) } else { Err(err) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resumes_existing_file_and_rotates_without_splitting_writes() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("reth.log");
        fs::write(&path, "preexisting")?;
        let mut writer = FileWriter::new(path.clone(), 4, 2)?;
        for chunk in [b"first".as_slice(), b"second", b"third"] {
            writer.write_all(chunk)?;
        }
        writer.flush()?;
        assert_eq!(fs::read(&path)?, b"third");
        assert_eq!(fs::read(numbered_path(&path, 1))?, b"second");
        assert_eq!(fs::read(numbered_path(&path, 2))?, b"first");
        assert!(!numbered_path(&path, 3).exists());
        Ok(())
    }

    #[test]
    fn keeps_writing_when_rotation_fails() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("reth.log");
        fs::create_dir(numbered_path(&path, 1))?;
        fs::write(&path, "before")?;
        let mut writer = FileWriter::new(path.clone(), 1, 1)?;
        writer.write_all(b"after")?;
        writer.flush()?;
        assert_eq!(fs::read(&path)?, b"beforeafter");
        Ok(())
    }
}
