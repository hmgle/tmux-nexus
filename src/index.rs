use std::{fs::File, io::BufReader, path::Path};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const INDEX_VERSION: u32 = 3;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PaneSnapshot {
    pub location: String,
    pub pane_id: String,
    pub command: String,
    pub window_name: String,
    #[serde(default)]
    pub history_start_line: usize,
    pub lines: Vec<String>,
}

impl PaneSnapshot {
    pub fn location(&self) -> &str {
        &self.location
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Record {
    pub pane_index: usize,
    pub line_index: usize,
    pub grid_line_index: Option<usize>,
}

impl Record {
    pub fn raw_line_no(&self) -> usize {
        self.grid_line_index.unwrap_or(self.line_index) + 1
    }

    pub fn grid_line_no(&self) -> Option<usize> {
        self.grid_line_index.map(|index| index + 1)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SearchIndex {
    pub version: u32,
    pub panes: Vec<PaneSnapshot>,
    pub records: Vec<Record>,
}

impl SearchIndex {
    pub fn load(path: &Path) -> Result<Self> {
        let file =
            File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
        let index: Self = serde_json::from_reader(BufReader::new(file))
            .with_context(|| format!("failed to parse {}", path.display()))?;
        if index.version != INDEX_VERSION {
            anyhow::bail!(
                "unsupported index version {} (expected {INDEX_VERSION})",
                index.version
            );
        }
        Ok(index)
    }

    pub fn record(&self, id: usize) -> Option<&Record> {
        self.records.get(id)
    }

    pub fn pane_for(&self, record: &Record) -> Option<&PaneSnapshot> {
        self.panes.get(record.pane_index)
    }

    pub fn text_for(&self, record: &Record) -> Option<&str> {
        self.pane_for(record)?
            .lines
            .get(record.line_index)
            .map(String::as_str)
    }

    #[allow(dead_code)]
    pub fn legacy_tsv(&self, record: &Record) -> Option<String> {
        let pane = self.pane_for(record)?;
        let line_no = pane.history_start_line + record.raw_line_no();
        let text = self.text_for(record)?;
        Some(format!(
            "{}\t{}\t{}\t{}\t{}\t{}",
            pane.pane_id, pane.location, pane.command, pane.window_name, line_no, text
        ))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LegacyRecord {
    pub pane_id: String,
    pub location: String,
    pub command: String,
    pub window_name: String,
    pub line_no: usize,
    pub text: String,
}

impl LegacyRecord {
    pub fn parse(value: &str) -> Option<Self> {
        let mut parts = value.splitn(6, '\t');
        Some(Self {
            pane_id: parts.next()?.to_string(),
            location: parts.next()?.to_string(),
            command: parts.next()?.to_string(),
            window_name: parts.next()?.to_string(),
            line_no: parts.next()?.parse().ok()?,
            text: parts
                .next()
                .unwrap_or_default()
                .trim_end_matches('\r')
                .to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{LegacyRecord, PaneSnapshot, Record, SearchIndex};

    #[test]
    fn parses_legacy_record_with_tabs_in_text() {
        let record = LegacyRecord::parse("%1\tmain:1.0\tzsh\tlogs\t7\talpha\tbeta").unwrap();
        assert_eq!(record.pane_id, "%1");
        assert_eq!(record.line_no, 7);
        assert_eq!(record.text, "alpha\tbeta");
    }

    #[test]
    fn record_lookup_uses_the_record_id_as_index() {
        let index = SearchIndex {
            panes: vec![PaneSnapshot {
                location: "s:1.0".into(),
                pane_id: "%1".into(),
                command: "zsh".into(),
                window_name: "main".into(),
                history_start_line: 0,
                lines: vec!["alpha".into()],
            }],
            records: vec![Record {
                pane_index: 0,
                line_index: 0,
                grid_line_index: Some(0),
            }],
            ..SearchIndex::default()
        };

        assert_eq!(
            index.record(0).and_then(|record| index.text_for(record)),
            Some("alpha")
        );
        assert!(index.record(1).is_none());
    }

    #[test]
    fn legacy_tsv_uses_absolute_history_line_number() {
        let index = SearchIndex {
            panes: vec![PaneSnapshot {
                location: "s:1.0".into(),
                pane_id: "%1".into(),
                command: "zsh".into(),
                window_name: "main".into(),
                history_start_line: 1200,
                lines: (1..=25)
                    .map(|line| {
                        if line == 25 {
                            "alpha".to_string()
                        } else {
                            String::new()
                        }
                    })
                    .collect(),
            }],
            records: vec![Record {
                pane_index: 0,
                line_index: 24,
                grid_line_index: Some(24),
            }],
            ..SearchIndex::default()
        };

        assert_eq!(
            index.legacy_tsv(&index.records[0]).as_deref(),
            Some("%1\ts:1.0\tzsh\tmain\t1225\talpha")
        );
    }
}
