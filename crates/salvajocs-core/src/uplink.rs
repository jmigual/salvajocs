//! How fast this PC sends while it uploads, from what its network cards count (ADR-0037).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use sysinfo::Networks;

/// How long an upload runs before its speed is told: connecting and slow start come first.
const WARM_UP: Duration = Duration::from_secs(5);

/// The speed, in bytes per second, below which an upload is slow: 2 Mbit/s.
const SLOW: u64 = 250_000;

/// The speed below which nearly nothing is sent: a PC at rest sends 1 or 2 kB per second.
const IDLE: u64 = 5_000;

/// An upload that ends within this is not worth a question, however slow.
const SOON: Duration = Duration::from_secs(10);

/// The bytes each network card sent so far, by its name, without loopback. Empty when the OS
/// does not tell.
pub fn bytes_sent() -> HashMap<String, u64> {
    let Ok(networks) = Networks::new_with_refreshed_list() else {
        return HashMap::new();
    };
    (networks.iter())
        .filter(|(_, card)| !card.ip_networks().iter().any(|ip| ip.addr.is_loopback()))
        .map(|(name, card)| {
            (
                name.to_string_lossy().into_owned(),
                card.total_transmitted(),
            )
        })
        .collect()
}

/// How fast an upload goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Speed {
    /// The bytes sent per second. Other programs' traffic counts too, so the upload itself is at
    /// most this fast.
    pub per_second: u64,
    /// The bytes of the upload still to send.
    pub left: u64,
}

impl Speed {
    /// A speed of these figures.
    pub fn new(per_second: u64, left: u64) -> Self {
        Self { per_second, left }
    }

    /// How long the rest takes at this speed; `None` when nearly nothing is sent.
    pub fn time_left(&self) -> Option<Duration> {
        (self.per_second >= IDLE).then(|| Duration::from_secs(self.left / self.per_second))
    }

    /// Whether the upload is so slow that the user should know.
    pub fn is_slow(&self) -> bool {
        self.per_second < SLOW && self.time_left().is_none_or(|left| left >= SOON)
    }
}

/// Measures the upload speed, from the figures of [`bytes_sent`].
#[derive(Debug, Default)]
pub struct Uplink {
    /// The size of the upload measured, when it was first seen and what was sent by then.
    upload: Option<(u64, Instant, HashMap<String, u64>)>,
}

impl Uplink {
    /// Takes what was `sent` by `now`, with uploads of `uploading` bytes unconfirmed, and returns
    /// the average speed since they started. `None` while nothing uploads, in its first seconds,
    /// and once everything is sent and only the server's answer is missing.
    pub fn observe(
        &mut self,
        now: Instant,
        uploading: u64,
        sent: HashMap<String, u64>,
    ) -> Option<Speed> {
        let (size, start, before) = match &self.upload {
            Some(upload) if uploading > 0 && upload.0 == uploading => upload,
            _ => {
                self.upload = (uploading > 0).then_some((uploading, now, sent));
                return None;
            }
        };
        let elapsed = now.duration_since(*start);
        // The busiest card, not their sum: a VPN's traffic passes through two.
        let sent = (sent.iter())
            .filter_map(|(name, sent)| Some(sent.saturating_sub(*before.get(name)?)))
            .max()?;
        (elapsed >= WARM_UP && sent < *size).then(|| {
            let per_second = sent as f64 / elapsed.as_secs_f64();
            Speed::new(per_second as u64, size - sent)
        })
    }
}

#[cfg(test)]
mod tests;
