use std::time::Duration;

const SLEEP_THRESHOLD: Duration = Duration::from_secs(60);

#[derive(Clone, Copy)]
struct Sample {
    continuous: Duration,
    uptime: Duration,
}

impl Sample {
    fn slept_since(self, before: Self) -> Option<Duration> {
        let elapsed = self.continuous.checked_sub(before.continuous)?;
        let awake = self.uptime.checked_sub(before.uptime)?;
        let slept = elapsed.checked_sub(awake)?;
        (slept > SLEEP_THRESHOLD).then_some(slept)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_sleep_gap_yields_one_wake() {
        let sample = |continuous, uptime| Sample {
            continuous: Duration::from_secs(continuous),
            uptime: Duration::from_secs(uptime),
        };
        let samples = [
            sample(100, 10),
            sample(175, 25),
            sample(490, 40),
            sample(505, 55),
            sample(400, 70),
        ];
        let wakes: Vec<_> = samples
            .windows(2)
            .filter_map(|pair| pair[1].slept_since(pair[0]))
            .collect();
        assert_eq!(wakes, [Duration::from_secs(300)]);
    }
}
