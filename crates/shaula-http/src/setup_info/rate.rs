use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

struct Bucket {
    at: Instant,
    tokens: f64,
}
struct RateState {
    entries: HashMap<[u8; 32], Bucket>,
    last_evicted: Option<Instant>,
}
pub(super) struct RateLimit {
    state: Mutex<RateState>,
    rate: u32,
    burst: u32,
}

impl RateLimit {
    pub(super) fn new(rate: u32, burst: u32) -> Self {
        Self {
            state: Mutex::new(RateState {
                entries: HashMap::new(),
                last_evicted: None,
            }),
            rate,
            burst,
        }
    }

    pub(super) async fn allow(&self, capability: &str) -> bool {
        let now = Instant::now();
        let key: [u8; 32] = Sha256::digest(capability.as_bytes()).into();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let due = state
            .last_evicted
            .is_none_or(|at| now.saturating_duration_since(at) >= Duration::from_secs(30));
        if due || state.entries.len() >= 16384 {
            state
                .entries
                .retain(|_, bucket| now.duration_since(bucket.at).as_secs() < 60);
            state.last_evicted = Some(now);
        }
        if state.entries.len() >= 16384 && !state.entries.contains_key(&key) {
            return false;
        }
        let bucket = state.entries.entry(key).or_insert(Bucket {
            at: now,
            tokens: f64::from(self.burst),
        });
        bucket.tokens = (bucket.tokens
            + now.duration_since(bucket.at).as_secs_f64() * f64::from(self.rate))
        .min(f64::from(self.burst));
        bucket.at = now;
        if bucket.tokens < 1.0 {
            return false;
        }
        bucket.tokens -= 1.0;
        true
    }
}
