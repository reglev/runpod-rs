//! Runpod reports layer transitions, not a byte total. Repeated SSE backfills
//! must not count a layer twice or move it backwards.
use std::collections::BTreeMap;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Layer {
    Waiting,
    Downloading,
    Downloaded,
    Extracting,
    Done,
}

#[derive(Default)]
pub struct Progress {
    layers: BTreeMap<String, Layer>,
    pub image_ready: bool,
    pub last_error: Option<String>,
}

impl Progress {
    pub fn observe(&mut self, lines: &[String], started: Option<&str>) {
        for line in lines {
            let Some((ts, detail)) = line.split_once(' ') else {
                continue;
            };
            if let Some(start) = started
                && ts.ends_with('Z')
                && start.ends_with('Z')
                && ts.get(..19) < start.get(..19)
            {
                continue;
            }
            let lower = detail.to_ascii_lowercase();
            if lower.contains("error")
                || lower.contains("failed")
                || lower.contains("denied")
                || lower.contains("no space left")
            {
                self.last_error = Some(line.clone());
            }
            if lower.starts_with("status: downloaded") || lower.contains("image is up to date") {
                self.image_ready = true;
            }
            let Some((id, state)) = lower.split_once(' ') else {
                continue;
            };
            let id = id.trim_end_matches(':');
            if !(8..=64).contains(&id.len()) || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            let next = if state.starts_with("pull complete") || state.starts_with("already exists")
            {
                Layer::Done
            } else if state.starts_with("extracting") {
                Layer::Extracting
            } else if state.starts_with("download complete")
                || state.starts_with("verifying checksum")
            {
                Layer::Downloaded
            } else if state.starts_with("downloading") {
                Layer::Downloading
            } else if state.starts_with("pulling fs layer") || state.starts_with("waiting") {
                Layer::Waiting
            } else {
                continue;
            };
            let layer = self.layers.entry(id.to_owned()).or_insert(next);
            *layer = (*layer).max(next);
        }
    }

    pub fn required_cuda(&self) -> Option<&str> {
        let (_, rest) = self.last_error.as_ref()?.split_once("cuda>=")?;
        rest.split(|ch: char| !ch.is_ascii_digit() && ch != '.')
            .next()
            .filter(|s| !s.is_empty())
    }

    pub fn counts(&self) -> (usize, usize, usize, usize) {
        let count = |state| self.layers.values().filter(|v| **v == state).count();
        (
            count(Layer::Downloading),
            count(Layer::Extracting),
            count(Layer::Done),
            self.layers.len(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(ts: &str, detail: &str) -> String {
        format!("{ts} {detail}")
    }

    #[test]
    fn tracks_layer_progress_monotonically() {
        let mut p = Progress::default();
        let id = "abcdef0123456789";
        let ts = "2026-01-01T00:00:00Z";
        p.observe(&[line(ts, &format!("{id} Pulling fs layer"))], None);
        assert_eq!(p.counts(), (0, 0, 0, 1));
        p.observe(&[line(ts, &format!("{id} Downloading"))], None);
        assert_eq!(p.counts(), (1, 0, 0, 1));
        p.observe(&[line(ts, &format!("{id} Download complete"))], None);
        assert_eq!(p.counts(), (0, 0, 0, 1));
        p.observe(&[line(ts, &format!("{id} Extracting"))], None);
        assert_eq!(p.counts(), (0, 1, 0, 1));
        p.observe(&[line(ts, &format!("{id} Pull complete"))], None);
        assert_eq!(p.counts(), (0, 0, 1, 1));
        // A backfilled earlier state must not move a done layer backwards.
        p.observe(&[line(ts, &format!("{id} Downloading"))], None);
        assert_eq!(p.counts(), (0, 0, 1, 1));
    }

    #[test]
    fn repeated_tails_do_not_double_count() {
        let mut p = Progress::default();
        let ts = "2026-01-01T00:00:00Z";
        let tail = vec![
            line(ts, "aaaaaaaa Downloading"),
            line(ts, "bbbbbbbb Downloading"),
            line(ts, "bbbbbbbb Download complete"),
            line(ts, "cccccccc Extracting"),
        ];
        p.observe(&tail, None);
        let first = p.counts();
        assert_eq!(first, (1, 1, 0, 3));
        p.observe(&tail, None);
        p.observe(&tail, None);
        assert_eq!(p.counts(), first);
    }

    #[test]
    fn filters_lines_before_previous_start() {
        let mut p = Progress::default();
        let started = "2026-01-01T00:00:10Z";
        p.observe(
            &[
                line("2026-01-01T00:00:09Z", "aaaaaaaa Downloading"),
                line("2026-01-01T00:00:11Z", "bbbbbbbb Downloading"),
                line("2026-01-01T00:00:00Z", "error: old failure"),
            ],
            Some(started),
        );
        assert_eq!(p.counts(), (1, 0, 0, 1));
        assert!(p.last_error.is_none());
        // Lines at or after the start boundary are kept.
        p.observe(
            &[line("2026-01-01T00:00:10Z", "cccccccc Pull complete")],
            Some(started),
        );
        assert_eq!(p.counts(), (1, 0, 1, 2));
    }

    #[test]
    fn persistent_cuda_error_after_unrelated_lines() {
        let mut p = Progress::default();
        let ts = "2026-01-01T00:00:00Z";
        p.observe(
            &[line(ts, "error: requires cuda>=12.4 but driver is older")],
            None,
        );
        assert_eq!(p.required_cuda(), Some("12.4"));
        p.observe(
            &[
                line(ts, "aaaaaaaa Downloading"),
                line(ts, "bbbbbbbb Extracting"),
                line(ts, "cccccccc Pull complete"),
                line(ts, "Status: Downloaded newer image"),
            ],
            None,
        );
        assert!(p.image_ready);
        assert_eq!(p.required_cuda(), Some("12.4"));
        assert!(p.last_error.is_some());
    }
}
