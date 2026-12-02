//! `cron-rs edit`: open the config file in an editor and validate it before saving (like `crontab -e`).

use crate::config::loader::ConfigLoader;
use anyhow::{anyhow, Context};
use std::fs::OpenOptions;
use std::io::{BufRead, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const TEMPLATE: &str = include_str!("config/default_config.yml");
const EMPTY_CONFIG: &str = "tasks: []\n";

#[derive(Debug, PartialEq, Eq)]
pub enum EditOutcome {
    /// `valid` is false when the user chose to save an invalid config anyway
    Saved { valid: bool },
    Unchanged,
    Discarded,
    Aborted,
}

/// Editor command from $VISUAL / $EDITOR, falling back to `vi`.
pub fn default_editor() -> String {
    ["VISUAL", "EDITOR"]
        .iter()
        .filter_map(|var| std::env::var(var).ok())
        .find(|e| !e.trim().is_empty())
        .unwrap_or_else(|| "vi".to_string())
}

/// Edits `path` with `editor` (a shell command, may contain arguments such as `code --wait`).
/// Prompts are read from `input` and written to stderr.
pub fn edit_config<R: BufRead>(
    path: &Path,
    cron_compat: bool,
    editor: &str,
    input: &mut R,
) -> anyhow::Result<EditOutcome> {
    let original = if path.exists() {
        if !path.is_file() {
            return Err(anyhow!("Config path {} is not a file", path.display()));
        }
        // Fail early instead of losing the user's edits at the end. Opening without truncate does not modify the file.
        OpenOptions::new()
            .write(true)
            .open(path)
            .with_context(|| format!("Config file {} is not writable", path.display()))?;
        Some(std::fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?)
    } else {
        None
    };

    let initial = match &original {
        Some(contents) => contents.clone(),
        None => {
            let answer = prompt(
                input,
                &format!(
                    "Config file {} does not exist. Create it from the (t)emplate, start (e)mpty, or (a)bort? [t] ",
                    path.display()
                ),
            )?;
            match answer.as_deref() {
                Some("" | "t" | "template") => TEMPLATE.to_string(),
                Some("e" | "empty") => EMPTY_CONFIG.to_string(),
                _ => return Ok(EditOutcome::Aborted),
            }
        }
    };

    let mut tmp = TempFile::create(&initial)?;

    loop {
        run_editor(editor, &tmp.path)?;
        let edited = std::fs::read_to_string(&tmp.path)
            .with_context(|| format!("Failed to read edited file {}", tmp.path.display()))?;

        if original.as_deref() == Some(edited.as_str()) {
            return Ok(EditOutcome::Unchanged);
        }

        let valid = match ConfigLoader::new(tmp.path.clone(), cron_compat).check() {
            Ok(()) => true,
            Err(e) => {
                eprintln!("error: {:#}", e);
                let answer = prompt(input, "The config is not valid. (e)dit again, (d)iscard changes, or (s)ave anyway? [e] ")?;
                match answer.as_deref() {
                    Some("" | "e" | "edit") => continue,
                    Some("s" | "save") => false,
                    _ => return Ok(EditOutcome::Discarded),
                }
            }
        };

        // Someone else modified the file while it was being edited
        let current = std::fs::read_to_string(path).ok();
        if current != original {
            let answer = prompt(
                input,
                &format!("{} was modified while you were editing it. Overwrite it? [y/N] ", path.display()),
            )?;
            if !matches!(answer.as_deref(), Some("y" | "yes")) {
                tmp.keep();
                eprintln!("Your changes were kept in {}", tmp.path.display());
                return Ok(EditOutcome::Discarded);
            }
        }

        if let Err(e) = write_config(path, &edited, original.is_some() || current.is_some()) {
            tmp.keep();
            return Err(e.context(format!("Your changes were kept in {}", tmp.path.display())));
        }
        return Ok(EditOutcome::Saved { valid });
    }
}

/// Runs the editor through `sh` so that $EDITOR values with arguments work.
fn run_editor(editor: &str, file: &Path) -> anyhow::Result<()> {
    let status = Command::new("sh")
        .arg("-c")
        .arg(format!("{} \"$1\"", editor))
        .arg("sh")
        .arg(file)
        .status()
        .with_context(|| format!("Failed to run editor '{}'", editor))?;
    if !status.success() {
        return Err(anyhow!("Editor '{}' exited with {}, changes not saved", editor, status));
    }
    Ok(())
}

/// Reads one trimmed, lowercased line. Returns None on EOF.
fn prompt<R: BufRead>(input: &mut R, question: &str) -> anyhow::Result<Option<String>> {
    eprint!("{}", question);
    std::io::stderr().flush()?;
    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        eprintln!();
        return Ok(None);
    }
    Ok(Some(line.trim().to_lowercase()))
}

/// Existing files are overwritten in place, keeping their owner, permissions and symlinks.
/// New files are created with mode 0600, since configs may contain credentials (e.g. SMTP passwords).
fn write_config(path: &Path, contents: &str, exists: bool) -> anyhow::Result<()> {
    let mut file = if exists {
        OpenOptions::new().write(true).truncate(true).open(path)
    } else {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create directory {}", parent.display()))?;
        }
        OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)
    }
    .with_context(|| format!("Failed to open {} for writing", path.display()))?;

    file.write_all(contents.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

/// Private (0600) temp file with a .yml extension for syntax highlighting. Removed on drop unless kept.
struct TempFile {
    path: PathBuf,
    keep: bool,
}

impl TempFile {
    fn create(contents: &str) -> anyhow::Result<Self> {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.subsec_nanos();
        let path = std::env::temp_dir().join(format!("cron-rs-edit-{}-{}.yml", std::process::id(), nanos));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("Failed to create temp file {}", path.display()))?;
        let tmp = TempFile { path, keep: false };
        file.write_all(contents.as_bytes())?;
        Ok(tmp)
    }

    fn keep(&mut self) {
        self.keep = true;
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::os::unix::fs::PermissionsExt;

    const VALID: &str = "tasks:\n  - name: test\n    cmd: echo hi\n    every: 5 minute\n";
    const INVALID: &str = "tasks:\n  - name: test\n    cmd: echo hi\n";

    /// Temp directory removed when dropped
    struct TestDir(PathBuf);

    impl std::ops::Deref for TestDir {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn test_dir(name: &str) -> TestDir {
        let dir = std::env::temp_dir().join(format!("cron-rs-edit-test-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TestDir(dir)
    }

    /// Editor that writes the given contents, one per invocation (the last one repeats).
    fn fake_editor(dir: &Path, versions: &[&str]) -> String {
        for (i, v) in versions.iter().enumerate() {
            std::fs::write(dir.join(format!("v{}", i)), v).unwrap();
        }
        let script = dir.join("editor.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nn=$(cat {d}/count 2>/dev/null || echo 0)\nf={d}/v$n\n[ -f \"$f\" ] || f={d}/v{last}\ncp \"$f\" \"$1\"\necho $((n+1)) > {d}/count\n",
                d = dir.display(),
                last = versions.len() - 1
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script.display().to_string()
    }

    #[test]
    fn saves_valid_changes_and_keeps_permissions() {
        let dir = test_dir("valid");
        let path = dir.join("config.yml");
        std::fs::write(&path, EMPTY_CONFIG).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();

        let editor = fake_editor(&dir, &[VALID]);
        let outcome = edit_config(&path, false, &editor, &mut Cursor::new("")).unwrap();

        assert_eq!(outcome, EditOutcome::Saved { valid: true });
        assert_eq!(std::fs::read_to_string(&path).unwrap(), VALID);
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o640);
    }

    #[test]
    fn unchanged_file_is_not_written() {
        let dir = test_dir("unchanged");
        let path = dir.join("config.yml");
        std::fs::write(&path, VALID).unwrap();

        let outcome = edit_config(&path, false, "true", &mut Cursor::new("")).unwrap();
        assert_eq!(outcome, EditOutcome::Unchanged);
    }

    #[test]
    fn invalid_then_discard_keeps_original() {
        let dir = test_dir("discard");
        let path = dir.join("config.yml");
        std::fs::write(&path, VALID).unwrap();

        let editor = fake_editor(&dir, &[INVALID]);
        let outcome = edit_config(&path, false, &editor, &mut Cursor::new("d\n")).unwrap();

        assert_eq!(outcome, EditOutcome::Discarded);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), VALID);
    }

    #[test]
    fn invalid_then_edit_again_then_valid() {
        let dir = test_dir("again");
        let path = dir.join("config.yml");
        std::fs::write(&path, EMPTY_CONFIG).unwrap();

        let editor = fake_editor(&dir, &[INVALID, VALID]);
        let outcome = edit_config(&path, false, &editor, &mut Cursor::new("e\n")).unwrap();

        assert_eq!(outcome, EditOutcome::Saved { valid: true });
        assert_eq!(std::fs::read_to_string(&path).unwrap(), VALID);
    }

    #[test]
    fn invalid_then_save_anyway() {
        let dir = test_dir("anyway");
        let path = dir.join("config.yml");
        std::fs::write(&path, VALID).unwrap();

        let editor = fake_editor(&dir, &[INVALID]);
        let outcome = edit_config(&path, false, &editor, &mut Cursor::new("s\n")).unwrap();

        assert_eq!(outcome, EditOutcome::Saved { valid: false });
        assert_eq!(std::fs::read_to_string(&path).unwrap(), INVALID);
    }

    #[test]
    fn missing_file_abort() {
        let dir = test_dir("abort");
        let path = dir.join("config.yml");

        let outcome = edit_config(&path, false, "true", &mut Cursor::new("a\n")).unwrap();
        assert_eq!(outcome, EditOutcome::Aborted);
        assert!(!path.exists());
    }

    #[test]
    fn missing_file_created_from_template() {
        let dir = test_dir("create");
        let path = dir.join("sub/config.yml");

        // Editor saves the template unchanged
        let outcome = edit_config(&path, false, "true", &mut Cursor::new("\n")).unwrap();
        assert_eq!(outcome, EditOutcome::Saved { valid: true });
        assert_eq!(std::fs::read_to_string(&path).unwrap(), TEMPLATE);
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn editor_failure_does_not_write() {
        let dir = test_dir("fail");
        let path = dir.join("config.yml");
        std::fs::write(&path, VALID).unwrap();

        assert!(edit_config(&path, false, "false", &mut Cursor::new("")).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), VALID);
    }
}
