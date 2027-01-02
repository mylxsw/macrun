//! Server-owned daily observations. Paths, names and policies never enter the history.
use super::*;

pub(crate) const FILE: &str = "storage-trends.json";
pub(crate) const CAPABILITY: &str = "storage_fleet_v1";
const DAY: u64 = 86_400_000;
const WINDOW: u64 = 30 * DAY;
const MAX_MACHINES: usize = 256;
const MAX_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub(crate) struct Summary {
    pub used: u64,
    pub recoverable: u64,
    pub cleanable_entries: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
struct Point {
    // Server observation time, independent of worker clock skew.
    indexed_at: u64,
    used: u64,
    source_index: u64,
    #[serde(default)]
    incomplete: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
struct History(BTreeMap<String, Vec<Point>>);

impl History {
    fn prune(&mut self, time: u64) {
        self.0.retain(|_, points| {
            points.retain(|p| p.indexed_at <= time && time - p.indexed_at < WINDOW);
            !points.is_empty()
        });
    }

    fn observe(
        &mut self,
        key: &str,
        time: u64,
        source_index: u64,
        used: u64,
        incomplete: bool,
    ) -> Result<()> {
        ensure!(
            self.0.contains_key(key) || self.0.len() < MAX_MACHINES,
            "trend capacity reached"
        );
        let points = self.0.entry(key.to_owned()).or_default();
        if let Some(last) = points.last() {
            // Re-reading an old index must not create a new day's measurement.
            if last.source_index == source_index {
                return Ok(());
            }
            if last.indexed_at / DAY == time / DAY {
                points.pop();
            }
        }
        points.push(Point {
            indexed_at: time,
            used,
            source_index,
            incomplete,
        });
        Ok(())
    }

    fn attach(&self, row: &mut Value, time: u64) {
        let key = row["client_id"].as_str().unwrap_or("server");
        let points: Vec<_> = self
            .0
            .get(key)
            .into_iter()
            .flatten()
            .filter(|p| p.indexed_at <= time && time - p.indexed_at < WINDOW)
            .map(|p| json!({"indexed_at":p.indexed_at,"used":p.used,"incomplete":p.incomplete}))
            .collect();
        row["trend"] = json!(points);
    }

    fn load(cache: &Path) -> Result<Self> {
        let dir = fs::open_root(cache)?;
        let bytes = match fs::read(dir.as_raw_fd(), OsStr::new(FILE), MAX_BYTES as u64) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e.into()),
        };
        let history: Self = serde_json::from_slice(&bytes)?;
        ensure!(
            history.0.len() <= MAX_MACHINES
                && history.0.iter().all(|(key, points)| (key == "server"
                    || uuid::Uuid::parse_str(key).is_ok())
                    && points.len() <= 31
                    && points
                        .windows(2)
                        .all(|p| p[0].indexed_at / DAY < p[1].indexed_at / DAY)),
            "invalid trend cache"
        );
        Ok(history)
    }

    fn save(&self, cache: &Path) -> Result<()> {
        let dir = fs::open_root(cache)?;
        fs::write_cache(dir.as_raw_fd(), c"storage-trends.json", self, MAX_BYTES)?;
        Ok(())
    }
}

#[derive(Default, Debug, Serialize)]
pub(crate) struct Fleet {
    history: History,
    unavailable: bool,
}

impl Fleet {
    pub(crate) fn attach(&self, row: &mut Value) {
        self.history.attach(row, now());
        row["trend_error"] = json!(self.unavailable);
    }

    pub(crate) fn sample(cache: &Path, report: &Value, previous: &Self, time: u64) -> Self {
        let loaded = History::load(cache);
        let mut history = loaded.as_ref().unwrap_or(&previous.history).clone();
        history.prune(time);
        let mut unavailable = false;
        for row in report["machines"].as_array().into_iter().flatten() {
            let id = row["client_id"].as_str().unwrap_or("server");
            let (Some(indexed_at), Ok(categories)) = (
                row["index"]["indexed_at"].as_u64(),
                serde_json::from_value::<Breakdown>(row["categories"].clone()),
            ) else {
                continue;
            };
            if row["scan"]["error"].is_string() {
                continue;
            }
            let used = categories
                .managed
                .physical_bytes
                .saturating_add(categories.unmanaged.physical_bytes)
                .saturating_add(categories.external.physical_bytes);
            let incomplete = row["roots"].as_array().is_none_or(|roots| {
                roots.iter().any(|root| {
                    root["complete"] != true
                        || root["missing"] == true
                        || root["omitted_entries"].as_u64().unwrap_or(0) > 0
                })
            });
            if history
                .observe(id, time, indexed_at, used, incomplete)
                .is_err()
            {
                unavailable = true;
            }
        }
        if loaded.is_err()
            || (loaded.as_ref().ok() != Some(&history) && history.save(cache).is_err())
        {
            unavailable = true;
            crate::logging::event("server", "storage_trend_unavailable", json!({}));
            history = loaded.unwrap_or_else(|_| previous.history.clone());
            history.prune(time);
        }
        Self {
            history,
            unavailable,
        }
    }
}

// This stream is never dispatched as a CLI request. In particular, there is
// no caller-supplied operation name, workspace or lifecycle command.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Read {
    pub scan: bool,
    pub client_id: Option<String>,
    pub query: Value,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs as stdfs, os::unix::fs::symlink};

    fn report(index: u64, used: u64) -> Value {
        let mut categories = Breakdown::default();
        categories.managed.physical_bytes = used;
        json!({"machines":[{"name":"fixture","index":{"indexed_at":index},"categories":categories,
            "roots":[{"path":"private"}],"summary":{"used":used,"recoverable":0,"cleanable_entries":0}}]})
    }

    #[test]
    fn daily_samples_survive_restart_and_expire_at_exactly_thirty_days() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let t = 100 * DAY;
        let fresh = Fleet::default();
        for (index, used, at) in [
            (1, 10, t),
            (2, 20, t + 1),
            (2, 20, t + DAY),
            (3, 30, t + 2 * DAY),
        ] {
            Fleet::sample(&dir, &report(index, used), &fresh, at);
        }
        let mut row = json!({});
        let history = History::load(&dir).unwrap();
        history.attach(&mut row, t + WINDOW);
        assert_eq!(
            row["trend"],
            json!([{"indexed_at":t+1,"used":20,"incomplete":true},{"indexed_at":t+2*DAY,"used":30,"incomplete":true}])
        );
        history.attach(&mut row, t + WINDOW + 1);
        assert_eq!(row["trend"].as_array().unwrap().len(), 1);
        Fleet::sample(&dir, &json!({}), &fresh, t + WINDOW + 1);
        assert_eq!(History::load(&dir).unwrap().0["server"].len(), 1);
        eprintln!(
            "restart: same-day latest=20, unchanged index skipped, retained at 30d-1ms, pruned at 30d on read and disk"
        );
    }

    #[test]
    fn invalid_cache_and_missing_index_never_become_zero_samples() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let file = dir.join(FILE);
        stdfs::write(&file, b"{").unwrap();
        let failed = Fleet::sample(&dir, &report(1, 120), &Fleet::default(), now());
        assert!(failed.unavailable);
        assert_eq!(stdfs::read(&file).unwrap(), b"{");
        stdfs::write(&file, b"{}").unwrap();
        let mut missing = report(2, 0);
        missing["machines"][0]["index"]["indexed_at"] = Value::Null;
        let recovered = Fleet::sample(&dir, &missing, &failed, now());
        assert!(!recovered.unavailable);
        assert!(recovered.history.0.is_empty());
    }

    #[test]
    fn failed_reports_and_unsafe_store_do_not_replace_good_history() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let t = now();
        let good = Fleet::sample(&dir, &report(1, 100), &Fleet::default(), t - DAY);
        let mut failed = report(2, 0);
        failed["machines"][0]["scan"] = json!({"error":"failed"});
        let partial = Fleet::sample(&dir, &failed, &good, t);
        assert_eq!(partial.history, good.history);
        let file = dir.join(FILE);
        let backup = dir.join("backup");
        stdfs::rename(&file, &backup).unwrap();
        symlink(&backup, &file).unwrap();
        let unavailable = Fleet::sample(&dir, &report(3, 200), &good, t);
        assert!(unavailable.unavailable);
        assert_eq!(unavailable.history, good.history);
        assert!(file.is_symlink());
        stdfs::rename(&backup, &file).unwrap();
        assert_eq!(History::load(&dir).unwrap(), good.history);
        let recovered = Fleet::sample(&dir, &report(3, 200), &unavailable, t);
        assert!(!recovered.unavailable);
        assert_eq!(recovered.history.0["server"].len(), 2);
        assert!(
            !serde_json::to_string(&recovered)
                .unwrap()
                .contains("private")
        );
    }
}
