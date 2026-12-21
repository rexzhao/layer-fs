//! The cache lives exactly as long as one immutable snapshot. New mounts start empty.
use super::ResidentIndex;
use fs_winfsp::ops::{OpsError, OpsResult};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

type Names = Arc<Vec<(Arc<[u16]>, u64)>>;
struct Entry {
    id: u64,
    cost: usize,
    names: Names,
}
#[derive(Default)]
struct State {
    queue: VecDeque<Entry>,
    bytes: usize,
    hits: u64,
}
pub(super) struct NameCache {
    budget: usize,
    state: Mutex<State>,
}

impl NameCache {
    pub fn new(budget: usize) -> Self {
        Self {
            budget,
            state: Mutex::default(),
        }
    }
    pub fn stats(&self) -> (usize, u64) {
        let s = self.state.lock().unwrap();
        (s.bytes, s.hits)
    }
    pub fn names(&self, index: &ResidentIndex, id: u64) -> OpsResult<Names> {
        let items = index.list(id).ok_or(OpsError::NotADirectory)?;
        // Only wide directories enter the LRU. Small ones normally stream to DirBuffer.
        let wide = items.len() >= 1024;
        if wide {
            let mut s = self.state.lock().unwrap();
            if let Some(i) = s.queue.iter().position(|e| e.id == id) {
                let entry = s.queue.remove(i).unwrap();
                let hit = entry.names.clone();
                s.hits += 1;
                crate::io_profile::DIR_CACHE_HITS.add(1);
                s.queue.push_back(entry);
                return Ok(hit);
            }
        }
        // Encode outside the lock. Tree already stores Windows enumeration order.
        let mut names = Vec::with_capacity(items.len());
        let mut cost =
            size_of::<Entry>() + size_of::<Vec<(Arc<[u16]>, u64)>>() + 2 * size_of::<usize>();
        for (child, name) in items {
            let wide: Arc<[u16]> = String::from_utf8_lossy(name).encode_utf16().collect();
            cost += size_of::<(Arc<[u16]>, u64)>()
                + 2 * size_of::<usize>()
                + size_of_val(wide.as_ref()).next_multiple_of(size_of::<usize>());
            names.push((wide, child));
        }
        let names = Arc::new(names);
        if wide && cost <= self.budget {
            let mut s = self.state.lock().unwrap();
            if let Some(entry) = s.queue.iter().find(|e| e.id == id) {
                return Ok(entry.names.clone());
            }
            while s.bytes + cost > self.budget {
                let old = s.queue.pop_front().unwrap();
                s.bytes -= old.cost;
            }
            s.bytes += cost;
            s.queue.push_back(Entry {
                id,
                cost,
                names: names.clone(),
            });
        }
        Ok(names)
    }
}
