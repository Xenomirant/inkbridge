//! What each tablet showed last, kept in the config folder next to the
//! pairings (`displays.txt`), so a tablet starts on that display again
//! after the host restarts. One line per tablet, the one used last at the
//! end: `<fingerprint hex> <shown> <fill|sharp> <size step|->`, where
//! `<shown>` is `main`, `extra` or `display:<id>`.

use std::path::{Path, PathBuf};

use ib_transport::Fingerprint;

/// Tablets remembered at most; the one unused longest is forgotten first.
const MAX_TABLETS: usize = 64;

/// What a tablet shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shown {
    Main,
    /// A display other than the main one, by the id the OS lists it with.
    Display(u64),
    /// The tablet is an extra screen.
    Extra,
}

/// A tablet's display choice as it is kept between runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Remembered {
    pub shown: Shown,
    /// The kind of extra screen it chose: pixel for pixel, or filling it.
    pub sharp: bool,
    /// The size step it chose for its extra screen; `None`: the kind's default.
    pub step: Option<usize>,
}

/// The tablets' remembered choices, in a file or (tests, `--display` and
/// such without a config folder) in memory only.
#[derive(Debug, Default)]
pub struct Memory {
    tablets: Vec<(Fingerprint, Remembered)>,
    path: Option<PathBuf>,
}

impl Memory {
    /// Loads the choices from `path`; a missing file remembers nothing yet,
    /// and lines that can't be read are skipped.
    pub fn load(path: &Path) -> std::io::Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e),
        };
        let mut tablets: Vec<(Fingerprint, Remembered)> = Vec::new();
        for (fingerprint, remembered) in text.lines().filter_map(parse_line) {
            tablets.retain(|(fp, _)| *fp != fingerprint);
            tablets.push((fingerprint, remembered));
        }
        Ok(Self {
            tablets,
            path: Some(path.to_owned()),
        })
    }

    pub fn get(&self, tablet: Fingerprint) -> Option<Remembered> {
        self.tablets
            .iter()
            .find(|(fp, _)| *fp == tablet)
            .map(|(_, r)| *r)
    }

    /// Keeps what `tablet` shows now, writing the file if it changed.
    pub fn set(&mut self, tablet: Fingerprint, remembered: Remembered) {
        if self.tablets.last() == Some(&(tablet, remembered)) {
            return;
        }
        self.tablets.retain(|(fp, _)| *fp != tablet);
        self.tablets.push((tablet, remembered));
        let extra = self.tablets.len().saturating_sub(MAX_TABLETS);
        self.tablets.drain(..extra);
        if let Err(e) = self.save() {
            tracing::warn!("could not remember the tablet's display: {e}");
        }
    }

    /// Writes a new file and then puts it in place, so a crash never
    /// leaves half a file.
    fn save(&self) -> std::io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let text: String = self
            .tablets
            .iter()
            .map(|(fp, r)| format_line(*fp, *r))
            .collect();
        let new = path.with_extension("txt.new");
        std::fs::write(&new, text)?;
        std::fs::rename(&new, path)
    }
}

fn format_line(fingerprint: Fingerprint, r: Remembered) -> String {
    let shown = match r.shown {
        Shown::Main => "main".to_owned(),
        Shown::Extra => "extra".to_owned(),
        Shown::Display(id) => format!("display:{id}"),
    };
    let kind = if r.sharp { "sharp" } else { "fill" };
    let step = r.step.map_or_else(|| "-".to_owned(), |s| s.to_string());
    format!("{} {shown} {kind} {step}\n", fingerprint.to_hex())
}

fn parse_line(line: &str) -> Option<(Fingerprint, Remembered)> {
    let mut words = line.split_whitespace();
    let fingerprint = Fingerprint::from_hex(words.next()?)?;
    let shown = match words.next()? {
        "main" => Shown::Main,
        "extra" => Shown::Extra,
        other => Shown::Display(other.strip_prefix("display:")?.parse().ok()?),
    };
    let sharp = match words.next()? {
        "sharp" => true,
        "fill" => false,
        _ => return None,
    };
    let step = match words.next()? {
        "-" => None,
        n => Some(n.parse().ok()?),
    };
    Some((fingerprint, Remembered { shown, sharp, step }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fp(n: u8) -> Fingerprint {
        Fingerprint([n; 32])
    }

    #[test]
    fn choices_are_kept_in_the_file_and_bad_lines_skipped() {
        let dir = std::env::temp_dir().join(format!("ib-display-memory-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("displays.txt");
        let mut memory = Memory::load(&path).unwrap();
        assert_eq!(memory.get(fp(1)), None, "no file yet");
        let a = Remembered {
            shown: Shown::Display(69_733_632),
            sharp: false,
            step: None,
        };
        let b = Remembered {
            shown: Shown::Extra,
            sharp: true,
            step: Some(3),
        };
        memory.set(fp(1), a);
        memory.set(fp(2), b);
        let text = std::fs::read_to_string(&path).unwrap()
            + "not a line\n"
            + &fp(3).to_hex()
            + " display:x fill -\n";
        std::fs::write(&path, text).unwrap();

        let again = Memory::load(&path).unwrap();
        assert_eq!(again.get(fp(1)), Some(a));
        assert_eq!(again.get(fp(2)), Some(b));
        assert_eq!(again.get(fp(3)), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_tablet_unused_longest_is_forgotten_first() {
        let mut memory = Memory::default();
        let main = Remembered {
            shown: Shown::Main,
            sharp: false,
            step: None,
        };
        for n in 0..=u8::try_from(MAX_TABLETS).unwrap() {
            memory.set(fp(n), main);
        }
        assert_eq!(memory.get(fp(0)), None);
        assert_eq!(memory.get(fp(1)), Some(main));
        assert_eq!(memory.tablets.len(), MAX_TABLETS);
    }
}
