//! Binary output routing. `-o -` writes raw bytes to stdout; otherwise a file
//! is written and its path may be reported separately, never interleaved.

use std::io::Write;
use std::path::PathBuf;

use anyhow::{Context, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputTarget {
    Stdout,
    File(PathBuf),
}

/// Resolve `--output`. `-` means stdout; an omitted value uses `default_name`.
pub fn choose_output(
    output: &Option<PathBuf>,
    default_name: impl FnOnce() -> PathBuf,
) -> OutputTarget {
    match output {
        Some(path) if path.as_os_str() == "-" => OutputTarget::Stdout,
        Some(path) => OutputTarget::File(path.clone()),
        None => OutputTarget::File(default_name()),
    }
}

/// Write bytes to the chosen target. Returns the file path, or `None` for
/// stdout so callers know not to print status text there.
pub fn write_binary(target: &OutputTarget, bytes: &[u8]) -> Result<Option<PathBuf>> {
    match target {
        OutputTarget::Stdout => {
            let mut stdout = std::io::stdout().lock();
            stdout
                .write_all(bytes)
                .context("writing binary output to stdout")?;
            stdout.flush().context("flushing stdout")?;
            Ok(None)
        }
        OutputTarget::File(path) => {
            std::fs::write(path, bytes).with_context(|| format!("writing {}", path.display()))?;
            Ok(Some(path.clone()))
        }
    }
}
