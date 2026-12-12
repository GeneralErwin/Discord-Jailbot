use anyhow::{Context, bail};
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};

pub fn parse_duration(value: &str) -> anyhow::Result<String> {
    let seconds = parse_duration_seconds(value)?;
    let release_time = OffsetDateTime::now_utc() + Duration::seconds(seconds);

    Ok(release_time.format(&Rfc3339)?)
}

pub fn parse_duration_seconds(value: &str) -> anyhow::Result<i64> {
    let value = value.trim();
    let (number, multiplier) = if let Some(number) = value.strip_suffix('m') {
        (number, 60)
    } else if let Some(number) = value.strip_suffix('h') {
        (number, 3600)
    } else if let Some(number) = value.strip_suffix('d') {
        (number, 86400)
    } else if let Some(number) = value.strip_suffix('w') {
        (number, 604800)
    } else {
        bail!("Use m, h, d, or w for the duration unit");
    };

    let amount: i64 = number
        .parse()
        .context("Duration must begin with a number")?;

    if amount <= 0 {
        bail!("Duration must be greater than zero");
    }

    let seconds = amount
        .checked_mul(multiplier)
        .ok_or_else(|| anyhow::anyhow!("Duration is too large"))?;

    if seconds > 315_360_000 {
        bail!("Maximum sentence duration is 10 years");
    }

    Ok(seconds)
}

#[cfg(test)]
mod tests {
    use super::parse_duration_seconds;

    #[test]
    fn parses_supported_duration_units() {
        for (input, expected) in [
            ("30m", 1_800),
            ("2h", 7_200),
            ("3d", 259_200),
            ("1w", 604_800),
            (" 1w ", 604_800),
        ] {
            assert_eq!(parse_duration_seconds(input).unwrap(), expected);
        }
    }

    #[test]
    fn rejects_malformed_and_overlong_durations_without_panicking() {
        for input in [
            "",
            "m",
            "🙂",
            "1🙂",
            "0m",
            "-1h",
            "1M",
            "9223372036854775807w",
            "522w",
        ] {
            assert!(
                parse_duration_seconds(input).is_err(),
                "expected {input:?} to be rejected"
            );
        }
    }
}
