use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestartPolicy {
    Never,
    OnFailure {
        max_restarts: usize,
        within: Duration,
    },
}

pub(crate) struct RestartHistory {
    times: Box<[Option<Instant>]>,
    within: Duration,
    head: usize,
    count: usize,
}

impl RestartHistory {
    pub(crate) fn capacity(policy: RestartPolicy) -> Result<(usize, Duration), String> {
        match policy {
            RestartPolicy::Never => Ok((0, Duration::ZERO)),
            RestartPolicy::OnFailure {
                max_restarts,
                within,
            } if (1..=64).contains(&max_restarts)
                && !within.is_zero()
                && Instant::now().checked_add(within).is_some() =>
            {
                Ok((max_restarts, within))
            }
            _ => Err("restart policy requires 1..=64 restarts and a finite nonzero window".into()),
        }
    }

    pub(crate) fn new(policy: RestartPolicy) -> Result<Self, String> {
        let (capacity, within) = Self::capacity(policy)?;
        Ok(Self {
            times: storage(capacity)?,
            within,
            head: 0,
            count: 0,
        })
    }

    pub(crate) fn enabled(&self) -> bool {
        !self.times.is_empty()
    }

    pub(crate) fn admit(&mut self, now: Instant) -> bool {
        while self.count > 0 {
            let Some(oldest) = self.times[self.head] else {
                break;
            };
            if now.saturating_duration_since(oldest) < self.within {
                break;
            }
            self.times[self.head] = None;
            self.head = (self.head + 1) % self.times.len();
            self.count -= 1;
        }
        self.count < self.times.len()
    }

    pub(crate) fn record(&mut self, now: Instant) {
        let tail = (self.head + self.count) % self.times.len();
        self.times[tail] = Some(now);
        self.count += 1;
    }
}

fn storage<Value>(capacity: usize) -> Result<Box<[Option<Value>]>, String> {
    let mut values = Vec::new();
    values
        .try_reserve_exact(capacity)
        .map_err(|error| error.to_string())?;
    if values.capacity() != capacity {
        return Err("allocator changed requested supervision capacity".into());
    }
    values.resize_with(capacity, || None);
    Ok(values.into_boxed_slice())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rolling_window_expires_at_exact_boundary_without_growing() {
        let mut history = RestartHistory {
            times: storage(2).unwrap(),
            within: Duration::from_secs(10),
            head: 0,
            count: 0,
        };
        let start = Instant::now();
        assert!(history.admit(start));
        history.record(start);
        assert!(history.admit(start));
        history.record(start + Duration::from_secs(1));
        assert!(!history.admit(start + Duration::from_secs(9)));
        assert!(history.admit(start + Duration::from_secs(10)));
        history.record(start + Duration::from_secs(10));
        assert!(!history.admit(start + Duration::from_secs(10)));
        assert!(history.admit(start + Duration::from_secs(11)));
        history.record(start + Duration::from_secs(11));
        assert_eq!(history.count, 2);
        assert_eq!(history.times.len(), 2);
        assert!(history.admit(start + Duration::from_secs(30)));
        assert_eq!(history.count, 0);
    }
}
