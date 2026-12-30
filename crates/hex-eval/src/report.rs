use std::fmt;
use std::fs::{self, DirBuilder, File};
use std::io::{self, BufWriter, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use hex_adapters::clock::SystemClock;
use hex_application::Clock;
use serde::Serialize;

const PRIVATE_WARNING: &str = "Private fixtures. Do not commit or quote this report.";
const IGNORE: &[u8] = b"*\n";

#[derive(Serialize)]
pub enum Outcome {
    #[serde(rename = "extracted")]
    Extracted,
    #[serde(rename = "no Documents")]
    NoDocuments,
    #[serde(rename = "unreadable email")]
    UnreadableEmail,
}

impl fmt::Display for Outcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.serialize(formatter)
    }
}

#[derive(Serialize)]
pub struct Row {
    pub file: String,
    pub outcome: Outcome,
    pub true_positives: usize,
    pub misses: Vec<String>,
    pub false_positives: Vec<String>,
}

#[derive(Serialize)]
struct Summary {
    true_positives: usize,
    false_positives: usize,
    false_negatives: usize,
    precision: Option<f64>,
    recall: Option<f64>,
}

impl Summary {
    fn write(&self, out: &mut impl Write) -> io::Result<()> {
        writeln!(
            out,
            "TP: {}, FP: {}, FN: {}",
            self.true_positives, self.false_positives, self.false_negatives
        )?;
        let ratio =
            |value: Option<f64>| value.map_or_else(|| "n/a".into(), |value| format!("{value:.6}"));
        writeln!(
            out,
            "Precision: {}, recall: {}",
            ratio(self.precision),
            ratio(self.recall)
        )
    }
}

#[derive(Serialize)]
pub struct Report {
    set: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    warning: Option<&'static str>,
    summary: Summary,
    intakes: Vec<Row>,
}

impl Report {
    pub fn new(intakes: Vec<Row>, private: bool) -> Self {
        let (mut tp, mut fp, mut misses) = (0, 0, 0);
        for row in &intakes {
            tp += row.true_positives;
            fp += row.false_positives.len();
            misses += row.misses.len();
        }
        let ratio = |errors| (tp + errors != 0).then(|| tp as f64 / (tp + errors) as f64);
        Self {
            set: if private { "private" } else { "synthetic" },
            warning: private.then_some(PRIVATE_WARNING),
            summary: Summary {
                true_positives: tp,
                false_positives: fp,
                false_negatives: misses,
                precision: ratio(fp),
                recall: ratio(misses),
            },
            intakes,
        }
    }

    pub fn write(&self) -> io::Result<()> {
        let run = new_run(Path::new("eval-results"), SystemClock.now().unix_millis())?;
        let mut json = BufWriter::new(private_file(&run.join("report.json"))?);
        let pretty = serde_json::to_string_pretty(self)?;
        // serde_json handles C0 in strings. Escape the other non-printing characters without
        // changing decoded names, so viewing raw JSON cannot activate terminal or bidi controls.
        let mut start = 0;
        for (index, ch) in pretty.char_indices() {
            if ch == '\x7f' || (!ch.is_ascii() && ch.escape_debug().next() == Some('\\')) {
                json.write_all(&pretty.as_bytes()[start..index])?;
                for unit in ch.encode_utf16(&mut [0; 2]) {
                    write!(json, "\\u{unit:04x}")?;
                }
                start = index + ch.len_utf8();
            }
        }
        json.write_all(&pretty.as_bytes()[start..])?;
        writeln!(json)?;
        json.flush()?;

        let temporary = run.join("report.md.tmp");
        let written = {
            let mut markdown = BufWriter::new(private_file(&temporary)?);
            self.markdown(&mut markdown).and_then(|()| markdown.flush())
        };
        if let Err(error) = written.and_then(|()| fs::rename(&temporary, run.join("report.md"))) {
            let _ = fs::remove_file(temporary);
            return Err(error);
        }

        let mut stdout = io::stdout().lock();
        writeln!(stdout, "Intakes: {}", self.intakes.len())?;
        self.summary.write(&mut stdout)?;
        writeln!(stdout, "Reports: {}", run.display())
    }

    fn markdown(&self, out: &mut impl Write) -> io::Result<()> {
        writeln!(out, "# Document detection ({})\n", self.set)?;
        if let Some(warning) = self.warning {
            writeln!(out, "> {warning}\n")?;
        }
        writeln!(out, "Intakes: {}\n", self.intakes.len())?;
        self.summary.write(out)?;
        for row in &self.intakes {
            write!(out, "\n## ")?;
            markdown_name(out, &row.file)?;
            writeln!(
                out,
                "\n\n- Outcome: {}\n- True positives: {}",
                row.outcome, row.true_positives
            )?;
            for name in &row.misses {
                write!(out, "- Miss: ")?;
                markdown_name(out, name)?;
                writeln!(out)?;
            }
            for name in &row.false_positives {
                write!(out, "- False positive: ")?;
                markdown_name(out, name)?;
                writeln!(out)?;
            }
        }
        Ok(())
    }
}

fn markdown_name(out: &mut impl Write, name: &str) -> io::Result<()> {
    // Code spans disable Markdown and autolinks; escaped backticks cannot close the span.
    out.write_all(b"` ")?;
    for ch in name.chars() {
        if ch == '`' {
            out.write_all(br"\u{60}")?;
        } else if ch.is_ascii_graphic() || ch == ' ' {
            write!(out, "{ch}")?;
        } else {
            write!(out, "{}", ch.escape_debug())?;
        }
    }
    out.write_all(b" `")
}

fn private_file(path: &Path) -> io::Result<File> {
    let file = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

fn new_run(root: &Path, millis: u64) -> io::Result<PathBuf> {
    let mut private = DirBuilder::new();
    private.mode(0o700);
    // Creation modes prevent excess access; chmod restores bits masked by the umask.
    let private_mode = fs::Permissions::from_mode(0o700);
    let ignore = root.join(".gitignore");
    match private.create(root) {
        Ok(()) => fs::set_permissions(root, private_mode.clone())?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let metadata = root.symlink_metadata()?;
            if !metadata.is_dir() || metadata.permissions().mode() & 0o022 != 0 {
                return Err(io::Error::other(
                    "not a real directory protected from other writers",
                ));
            }
            match ignore.symlink_metadata() {
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    let mut unguarded = false;
                    for entry in fs::read_dir(root)? {
                        if entry?.file_name() == ".gitignore" {
                            unguarded = false;
                            break;
                        }
                        unguarded = true;
                    }
                    if unguarded {
                        return Err(io::Error::other(
                            "directory is nonempty and has no .gitignore; move the files or run elsewhere",
                        ));
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Err(error) => return Err(error),
    }
    match File::options()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&ignore)
    {
        Ok(mut file) => {
            // Complete the chmod before another run can accept the guard.
            if let Err(error) = file
                .set_permissions(fs::Permissions::from_mode(0o644))
                .and_then(|()| file.write_all(IGNORE))
            {
                return Err(match fs::remove_file(&ignore) {
                    Ok(()) => error,
                    Err(cleanup) => io::Error::other(format!(
                        "{error}; could not remove failed .gitignore: {cleanup}"
                    )),
                });
            }
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let metadata = ignore.symlink_metadata()?;
            if !metadata.is_file()
                || metadata.permissions().mode() & 0o022 != 0
                || metadata.len() != IGNORE.len() as u64
                || fs::read(&ignore)? != IGNORE
            {
                return Err(io::Error::other(
                    "existing .gitignore must be a regular file containing only '*\\n' and protected from other writers",
                ));
            }
        }
        Err(error) => return Err(error),
    }
    for suffix in 0u64.. {
        let name = if suffix == 0 {
            millis.to_string()
        } else {
            format!("{millis}-{suffix}")
        };
        let run = root.join(name);
        match private.create(&run) {
            Ok(()) => {
                fs::set_permissions(&run, private_mode)?;
                return Ok(run);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    unreachable!("run directory suffixes exhausted")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_an_existing_run_when_the_timestamp_collides() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("eval-results");
        let first = new_run(&root, 123).unwrap();
        assert_eq!(first, root.join("123"));
        let report = first.join("report.json");
        fs::write(&report, "original report").unwrap();

        let second = new_run(&root, 123).unwrap();
        assert_eq!(second, root.join("123-1"));
        assert_eq!(fs::read_to_string(report).unwrap(), "original report");
        assert_eq!(fs::read_dir(first).unwrap().count(), 1);
        assert_eq!(fs::read_dir(second).unwrap().count(), 0);
    }
}
