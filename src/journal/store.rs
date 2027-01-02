//! Append short segments so a crash cannot destroy the preceding session.
//! Rotation follows time in use, not the wall clock or time spent offline.
use super::*;
use std::{
    collections::BTreeMap,
    fs::OpenOptions,
    io::{self, BufRead, BufReader},
};

const KEEP: u64 = 30 * 60 * 1000;
const SEGMENT: u64 = 30_000;
const LIMIT: u64 = 10_000_000;

pub(super) struct Store {
    dir: PathBuf,
    sizes: BTreeMap<u64, u64>,
    elapsed: u64,
    last: Option<(u64, Instant)>,
    loaded: bool,
}

impl Store {
    pub(super) fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            sizes: BTreeMap::new(),
            elapsed: 0,
            last: None,
            loaded: false,
        }
    }
    fn path(&self, k: u64) -> PathBuf {
        self.dir.join(format!("{k:016}.jsonl"))
    }

    fn scan(&mut self) -> Result<()> {
        self.sizes.clear();
        fs::create_dir_all(&self.dir)?;
        for e in fs::read_dir(&self.dir)? {
            let e = e?;
            if e.file_type()?.is_file()
                && let Some(key) = e
                    .path()
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .and_then(|s| s.parse::<u64>().ok())
                && self.path(key) == e.path()
            {
                self.sizes.insert(key, e.metadata()?.len());
            }
        }
        Ok(())
    }

    fn load(&mut self) -> Result<()> {
        if self.loaded {
            return Ok(());
        }
        self.scan()?;
        self.trim(0)?;
        if let Some((&k, _)) = self.sizes.last_key_value() {
            let mut last = 0;
            self.lines(k, |r| last = r.active_ms)?;
            self.elapsed = self.elapsed.max(last).max(k.saturating_mul(SEGMENT));
            // A process or disk-full interruption can leave an unfinished line.
            let mut f = fs::File::open(self.path(k))?;
            use io::{Seek, SeekFrom};
            if f.metadata()?.len() > 0 {
                f.seek(SeekFrom::End(-1))?;
                let mut tail = [0];
                f.read_exact(&mut tail)?;
                if tail[0] != b'\n' {
                    // A valid line is bounded to 4 KiB. Preserve every complete
                    // observation before the cut, even at a rotation boundary.
                    let len = f.metadata()?.len();
                    let mut buf = vec![0; len.min(4096) as usize];
                    f.seek(SeekFrom::Start(len - buf.len() as u64))?;
                    f.read_exact(&mut buf)?;
                    let good = buf
                        .iter()
                        .rposition(|&c| c == b'\n')
                        .map_or(0, |i| len - (buf.len() - i - 1) as u64);
                    OpenOptions::new()
                        .write(true)
                        .open(self.path(k))?
                        .set_len(good)?;
                    self.sizes.insert(k, good);
                }
            }
        }
        self.loaded = true;
        Ok(())
    }

    fn lines(&self, k: u64, mut visit: impl FnMut(Row)) -> Result<()> {
        let f = BufReader::new(fs::File::open(self.path(k))?.take(LIMIT));
        for line in f.split(b'\n') {
            let line = line?;
            if line.len() <= 4096
                && let Ok(row) = serde_json::from_slice::<Row>(&line)
                && row.active_ms / SEGMENT == k
            {
                visit(row);
            }
        }
        Ok(())
    }

    fn trim(&mut self, extra: u64) -> Result<()> {
        let mut size = self.sizes.values().fold(extra, |s, &n| s.saturating_add(n));
        while let Some((&key, &n)) = self.sizes.first_key_value() {
            if size <= LIMIT
                && key.saturating_add(1).saturating_mul(SEGMENT) > self.elapsed.saturating_sub(KEEP)
            {
                break;
            }
            fs::remove_file(self.path(key))?;
            self.sizes.remove(&key);
            size = size.saturating_sub(n);
        }
        Ok(())
    }

    pub(super) fn append(
        &mut self,
        session: Option<&SessionLog>,
        event: Event,
        sample: Option<Sample>,
        utc: u64,
        at: Instant,
    ) -> Result<()> {
        self.load()?;
        let id = session.map_or(0, |s| s.id);
        let mut cursor = at;
        if let Some((last_id, t)) = self.last
            && id != 0
            && last_id == id
        {
            let delta = at.saturating_duration_since(t).as_millis() as u64;
            self.elapsed = self.elapsed.saturating_add(delta);
            // Retain fractional milliseconds and ignore reordered producers.
            cursor = t + Duration::from_millis(delta);
        }
        self.last = Some((id, cursor));
        let row = Row {
            utc_ms: utc,
            active_ms: self.elapsed,
            session: format!("{id:016x}"),
            session_ms: session.map_or(0, |s| {
                at.saturating_duration_since(s.start).as_millis() as u64
            }),
            event,
            device: session
                .filter(|_| {
                    sample.is_some() || matches!(event, Event::Connecting | Event::Reconnecting)
                })
                .map(|s| s.device.clone()),
            sample,
        };
        let mut data = serde_json::to_vec(&row)?;
        data.push(b'\n');
        self.trim(data.len() as u64)?;
        let k = self.elapsed / SEGMENT;
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.path(k))?;
        if let Err(err) = f.write_all(&data) {
            self.loaded = false;
            return Err(err.into());
        }
        *self.sizes.entry(k).or_default() += data.len() as u64;
        Ok(())
    }

    pub(super) fn read(&mut self) -> Result<Vec<Row>> {
        self.load()?;
        let mut rows = Vec::new();
        for &k in self.sizes.keys() {
            self.lines(k, |row| {
                if self.elapsed.saturating_sub(row.active_ms) < KEEP {
                    rows.push(row);
                }
            })?;
        }
        Ok(rows)
    }
    pub(super) fn clear(&mut self) -> Result<()> {
        self.loaded = false;
        self.scan()?;
        for &key in self.sizes.keys() {
            fs::remove_file(self.path(key))?;
        }
        *self = Self::new(self.dir.clone());
        Ok(())
    }
}
