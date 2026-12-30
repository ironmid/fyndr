//! User preferences, stored as `key=value` lines in `settings.txt` next to the index.

use fyndr_core::paths;
use std::fs;
use std::path::PathBuf;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    pub show_hidden: bool,
    /// Start in the folder that was open last time instead of "Bu bilgisayar".
    pub reopen_last: bool,
    pub last_folder: Option<PathBuf>,
}

fn path() -> PathBuf {
    paths::data_dir().join("settings.txt")
}

impl Settings {
    pub fn load() -> Self {
        fs::read_to_string(path()).map(|s| Self::parse(&s)).unwrap_or_default()
    }

    pub fn save(&self) -> std::io::Result<()> {
        fs::create_dir_all(paths::data_dir())?;
        fs::write(path(), self.to_text())
    }

    fn parse(text: &str) -> Self {
        let mut s = Self::default();
        for (key, value) in text.lines().filter_map(|l| l.split_once('=')) {
            match key {
                "show_hidden" => s.show_hidden = value == "true",
                "reopen_last" => s.reopen_last = value == "true",
                "last_folder" if !value.is_empty() => s.last_folder = Some(PathBuf::from(value)),
                _ => {}
            }
        }
        s
    }

    fn to_text(&self) -> String {
        let folder = self.last_folder.as_ref().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        format!("show_hidden={}\nreopen_last={}\nlast_folder={folder}\n", self.show_hidden, self.reopen_last)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn survives_a_round_trip_and_ignores_unknown_lines() {
        let s = Settings { show_hidden: true, reopen_last: true, last_folder: Some(PathBuf::from(r"C:\a=b\ç")) };
        assert_eq!(Settings::parse(&format!("future=1\n{}garbage", s.to_text())), s);
        assert_eq!(Settings::parse(&Settings::default().to_text()), Settings::default());
    }
}
