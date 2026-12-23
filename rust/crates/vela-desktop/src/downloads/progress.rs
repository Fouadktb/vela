use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Default)]
pub struct Progress {
    pub bytes: u64,
    pub total_bytes: Option<u64>,
    // Count media segments across both HLS tracks, excluding init maps.
    pub segments: Option<(usize, usize)>,
    pub(crate) rate: Option<(Instant, u64)>,
}

impl Progress {
    pub const STALE_AFTER: Duration = Duration::from_secs(3);

    pub fn fraction(self) -> Option<f32> {
        let (done, total) = match self.segments {
            Some((done, total)) => (done as u64, total as u64),
            None => (self.bytes, self.total_bytes?),
        };
        (total > 0).then(|| (done as f64 / total as f64).min(1.0) as f32)
    }

    pub fn bytes_per_second(self, now: Instant) -> Option<u64> {
        self.rate.map(|(at, rate)| {
            if now.duration_since(at) >= Self::STALE_AFTER {
                0
            } else {
                rate
            }
        })
    }
}

// Measure on the transfer thread so a busy catalog or a hidden page doesn't
// distort the speed. Each new download starts with a fresh sampling window.
pub(super) struct Meter<'a> {
    emit: &'a mut dyn FnMut(Progress),
    progress: Progress,
    last: Instant,
    last_bytes: u64,
}

impl<'a> Meter<'a> {
    pub fn new(emit: &'a mut dyn FnMut(Progress), total_bytes: Option<u64>) -> Self {
        let progress = Progress {
            total_bytes,
            ..Default::default()
        };
        emit(progress);
        Self {
            emit,
            progress,
            last: Instant::now(),
            last_bytes: 0,
        }
    }

    pub fn bytes(&self) -> u64 {
        self.progress.bytes
    }

    pub fn start_segments(&mut self, total: usize) {
        self.progress.segments = Some((0, total));
        self.last = Instant::now();
        (self.emit)(self.progress);
    }

    pub fn segment_done(&mut self) {
        if let Some((done, total)) = &mut self.progress.segments {
            *done += 1;
            if *done == *total {
                (self.emit)(self.progress);
            }
        }
    }

    pub fn received(&mut self, n: usize) {
        self.progress.bytes += n as u64;
        self.sample(Instant::now());
    }

    fn sample(&mut self, now: Instant) {
        let elapsed = now.duration_since(self.last);
        if elapsed < Duration::from_millis(250) {
            return;
        }
        let seconds = elapsed.as_secs_f64();
        let speed = (self.progress.bytes - self.last_bytes) as f64 / seconds;
        // Smooth short bursts over roughly two seconds.
        let rate = match self.progress.rate {
            Some((_, previous)) if elapsed < Progress::STALE_AFTER => {
                speed + (previous as f64 - speed) * (-seconds / 2.0).exp()
            }
            _ => speed,
        };
        self.progress.rate = Some((now, rate.round() as u64));
        self.last = now;
        self.last_bytes = self.progress.bytes;
        (self.emit)(self.progress);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_uses_elapsed_time_smooths_and_expires() {
        let mut updates = Vec::new();
        let mut emit = |p| updates.push(p);
        let mut meter = Meter::new(&mut emit, Some(8192));
        let start = meter.last;
        meter.progress.bytes = 1024;
        meter.sample(start + Duration::from_millis(100));
        meter.sample(start + Duration::from_millis(500));
        meter.progress.bytes = 3072;
        meter.sample(start + Duration::from_secs(1));
        assert_eq!(updates.len(), 3);
        assert_eq!(updates[0].bytes_per_second(start), None);
        assert_eq!(
            updates[1].bytes_per_second(start + Duration::from_secs(1)),
            Some(2048)
        );
        assert_eq!(updates[1].fraction(), Some(0.125));
        let now = start + Duration::from_secs(1);
        assert!((2049..4096).contains(&updates[2].bytes_per_second(now).unwrap()));
        assert_eq!(
            updates[2].bytes_per_second(now + Progress::STALE_AFTER),
            Some(0)
        );
    }
}
