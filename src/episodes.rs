use serde_json::{Map, Value, json};

use crate::params::{ClipParams, FilterMode, FilterParams};

const NANOS_PER_SECOND: i64 = 1_000_000_000;
const MAX_PARAM_WINDOW: i64 = 3_600 * NANOS_PER_SECOND;

struct Episode {
    first: Map<String, Value>,
    deaths: Vec<Value>,
    left: i64,
    right: i64,
    last_death: i64,
}

fn nanoseconds(seconds: f64) -> Option<i64> {
    if !seconds.is_finite() {
        return None;
    }
    // Fixed-point times keep threshold comparisons exact and retain fractional selection bounds.
    let ticks = (seconds * NANOS_PER_SECOND as f64).round();
    // Keep headroom for subtraction and roll adjustments on validated timestamps.
    (ticks.abs() < (i64::MAX / 2 - MAX_PARAM_WINDOW) as f64).then_some(ticks as i64)
}

/// Filter events by time bounds, confidence threshold, and participant role.
pub fn filter_events(
    events: Vec<Value>,
    start: f64,
    end: f64,
    filter: &FilterParams,
) -> Result<Vec<Value>, String> {
    filter.validate()?;
    let mut selected = Vec::new();
    for (index, event) in events.into_iter().enumerate() {
        let time = event
            .get("t")
            .and_then(Value::as_f64)
            .ok_or_else(|| format!("У события смерти {} отсутствует числовое поле t", index + 1))?;
        if !(start..=end).contains(&time) {
            continue;
        }
        if filter.min_confidence > 0.0 {
            let conf = event
                .get("confidence")
                .and_then(Value::as_f64)
                .unwrap_or(1.0);
            if conf < filter.min_confidence {
                continue;
            }
        }
        let victim = event.get("victim").and_then(Value::as_str);
        let killer = event.get("killer").and_then(Value::as_str);
        let slot = event
            .get("victim_slot")
            .and_then(Value::as_str)
            .unwrap_or("");
        let matches = match filter.mode {
            FilterMode::All => true,
            FilterMode::OnlySubjectAny => {
                victim == Some("The Subject") || killer == Some("The Subject")
            }
            FilterMode::OnlySubjectKills => killer == Some("The Subject"),
            FilterMode::OnlySubjectDeaths => victim == Some("The Subject"),
            FilterMode::VictimLeft => slot.starts_with("left_"),
            FilterMode::VictimRight => slot.starts_with("right_"),
        };
        if matches {
            selected.push(event);
        }
    }
    Ok(selected)
}

/// Group deaths selected for the given video range using default clip parameters.
pub fn plan(events: Vec<Value>, start: f64, end: f64) -> Result<Vec<Value>, String> {
    plan_with(events, start, end, None, &ClipParams::default())
}

/// Group deaths into episodes and compute clip windows using custom `ClipParams`.
pub fn plan_with(
    events: Vec<Value>,
    select_start: f64,
    select_end: f64,
    video_duration: Option<f64>,
    params: &ClipParams,
) -> Result<Vec<Value>, String> {
    params.validate()?;
    if !select_start.is_finite() || !select_end.is_finite() || select_start > select_end {
        return Err("Конец выбранного диапазона раньше начала".into());
    }
    let (bound_start, bound_end) = if params.clamp_to_range {
        (select_start, select_end)
    } else {
        (0.0, video_duration.unwrap_or(select_end).max(select_end))
    };
    let range_start = nanoseconds(bound_start).ok_or("Некорректное начало выбранного диапазона")?;
    let range_end = nanoseconds(bound_end).ok_or("Некорректный конец выбранного диапазона")?;

    let pre_roll = nanoseconds(params.pre_roll_sec).ok_or("Некорректный pre-roll")?;
    let post_roll = nanoseconds(params.post_roll_sec).ok_or("Некорректный post-roll")?;
    let merge_gap = nanoseconds(params.merge_gap_sec).ok_or("Некорректный merge-gap")?;
    let min_window = nanoseconds(params.min_duration_sec).ok_or("Некорректная мин. длина")?;
    let max_window = nanoseconds(params.max_duration_sec).ok_or("Некорректная макс. длина")?;

    let mut timed_events = Vec::with_capacity(events.len());
    for (index, value) in events.into_iter().enumerate() {
        let Value::Object(event) = value else {
            return Err(format!("Событие смерти {} не является объектом", index + 1));
        };
        let time = event
            .get("t")
            .and_then(Value::as_f64)
            .and_then(nanoseconds)
            .ok_or_else(|| {
                format!(
                    "Некорректная отметка времени в событии смерти {}",
                    index + 1
                )
            })?;
        timed_events.push((time, event));
    }
    timed_events.sort_by_key(|(time, _)| *time);

    let mut episodes: Vec<Episode> = Vec::new();
    for (time, event) in timed_events {
        let right = range_end.min(time + post_roll);
        let current = if params.merge_enabled {
            episodes.last_mut().filter(|episode| {
                time - episode.last_death <= merge_gap && right - episode.left <= max_window
            })
        } else {
            None
        };
        if let Some(episode) = current {
            episode
                .first
                .entry("victims")
                .or_insert_with(|| Value::Array(Vec::new()))
                .as_array_mut()
                .ok_or("Поле victims должно быть массивом")?
                .push(event.get("victim").cloned().unwrap_or(Value::Null));
            episode.deaths.push(Value::Object(event));
            episode.right = right;
            episode.last_death = time;
        } else {
            episodes.push(Episode {
                first: event.clone(),
                deaths: vec![Value::Object(event)],
                left: range_start.max(time - pre_roll),
                right,
                last_death: time,
            });
        }
    }

    let mut result = Vec::with_capacity(episodes.len());
    for mut episode in episodes {
        let (mut left, mut right) = (episode.left, episode.right);
        if right - left < min_window {
            // Borrow context from the other side when the selection bounds cut a window short.
            right = range_end.min(left + min_window);
            left = range_start.max(right - min_window);
        }
        episode
            .first
            .insert("deaths".into(), Value::Array(episode.deaths));
        episode.first.insert(
            "window".into(),
            json!([
                left as f64 / NANOS_PER_SECOND as f64,
                right as f64 / NANOS_PER_SECOND as f64,
            ]),
        );
        result.push(Value::Object(episode.first));
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::plan;
    use serde_json::{Value, json};

    fn deaths(times: &[f64]) -> Vec<Value> {
        times.iter().map(|time| json!({"t": time})).collect()
    }

    #[test]
    fn sorts_deaths_and_preserves_event_metadata() {
        let first = json!({"t": 21.2, "victim": "one", "killer": "other", "victim_slot": 3});
        let second = json!({"t": 24.1, "victim": "two", "extra": {"flag": true}});
        let third = json!({"t": 25.5, "victim_slot": 4});
        let fourth = json!({"t": 31.0, "victim": "four"});
        let episodes = plan(
            vec![second.clone(), fourth.clone(), third.clone(), first.clone()],
            0.0,
            60.0,
        )
        .unwrap();

        assert_eq!(
            episodes,
            vec![
                json!({
                    "t": 21.2, "victim": "one", "killer": "other", "victim_slot": 3,
                    "victims": ["two", null], "deaths": [first, second, third],
                    "window": [11.2, 27.5],
                }),
                json!({"t": 31.0, "victim": "four", "deaths": [fourth], "window": [21.0, 33.0]}),
            ],
        );
    }

    #[test]
    fn splits_at_more_than_five_seconds_between_deaths() {
        let episodes = plan(deaths(&[11.004, 16.004, 21.005]), 0.0, 60.0).unwrap();

        assert_eq!(episodes.len(), 2);
        assert_eq!(episodes[0]["deaths"], json!(deaths(&[11.004, 16.004])));
        assert_eq!(episodes[0]["window"], json!([1.004, 18.004]));
        assert_eq!(episodes[1]["deaths"], json!(deaths(&[21.005])));
    }

    #[test]
    fn includes_a_twenty_second_window_and_splits_above_it() {
        let episodes = plan(deaths(&[30.002, 34.002, 38.002, 38.003]), 0.0, 80.0).unwrap();

        assert_eq!(episodes.len(), 2);
        assert_eq!(
            episodes[0]["deaths"],
            json!(deaths(&[30.002, 34.002, 38.002]))
        );
        assert_eq!(episodes[0]["window"], json!([20.002, 40.002]));
        assert_eq!(episodes[1]["window"], json!([28.003, 40.003]));
    }

    #[test]
    fn measures_the_cap_against_the_clamped_window() {
        let episodes = plan(deaths(&[86.0, 91.0, 95.0]), 0.0, 95.5).unwrap();

        assert_eq!(episodes.len(), 1);
        assert_eq!(episodes[0]["window"], json!([76.0, 95.5]));
    }

    #[test]
    fn extends_windows_to_twelve_seconds_at_fractional_boundaries() {
        let episodes = plan(deaths(&[10.001, 40.0]), 10.000_125, 40.000_275).unwrap();

        assert_eq!(episodes[0]["window"], json!([10.000_125, 22.000_125]));
        assert_eq!(episodes[1]["window"], json!([28.000_275, 40.000_275]));
    }

    #[test]
    fn uses_the_entire_selection_if_it_is_shorter_than_twelve_seconds() {
        let episodes = plan(deaths(&[10.0]), 9.1, 11.2).unwrap();

        assert_eq!(episodes[0]["window"], json!([9.1, 11.2]));
    }

    #[test]
    fn rejects_a_non_numeric_timestamp() {
        assert!(plan(vec![json!({"t": "12"})], 0.0, 60.0).is_err());
    }

    #[test]
    fn supports_custom_clip_params_and_disabled_merge() {
        use crate::params::ClipParams;
        let params = ClipParams {
            pre_roll_sec: 4.0,
            post_roll_sec: 3.0,
            merge_enabled: false,
            merge_gap_sec: 5.0,
            min_duration_sec: 7.0,
            max_duration_sec: 15.0,
            clamp_to_range: true,
        };
        let episodes = super::plan_with(deaths(&[20.0, 22.0]), 0.0, 60.0, None, &params).unwrap();
        assert_eq!(episodes.len(), 2);
        assert_eq!(episodes[0]["window"], json!([16.0, 23.0]));
        assert_eq!(episodes[1]["window"], json!([18.0, 25.0]));
    }

    #[test]
    fn unclamped_window_can_borrow_from_full_video_duration() {
        use crate::params::ClipParams;
        let params = ClipParams {
            clamp_to_range: false,
            ..ClipParams::default()
        };
        let episodes = super::plan_with(deaths(&[25.0]), 20.0, 40.0, Some(100.0), &params).unwrap();
        assert_eq!(episodes[0]["window"], json!([15.0, 27.0]));
    }

    #[test]
    fn filters_events_by_role_and_confidence() {
        use crate::params::{FilterMode, FilterParams};
        let events = vec![
            json!({"t": 10.0, "victim": "Blue", "killer": "The Subject", "victim_slot": "left_1", "confidence": 0.96}),
            json!({"t": 20.0, "victim": "The Subject", "killer": "Yellow", "victim_slot": "right_2", "confidence": 0.70}),
            json!({"t": 30.0, "victim": "Orange", "killer": "Green", "victim_slot": "right_3", "confidence": 0.90}),
        ];
        let kills = super::filter_events(
            events.clone(),
            0.0,
            60.0,
            &FilterParams {
                mode: FilterMode::OnlySubjectKills,
                min_confidence: 0.8,
            },
        )
        .unwrap();
        assert_eq!(kills.len(), 1);
        assert_eq!(kills[0]["t"], json!(10.0));

        let subject_any = super::filter_events(
            events,
            0.0,
            60.0,
            &FilterParams {
                mode: FilterMode::OnlySubjectAny,
                min_confidence: 0.6,
            },
        )
        .unwrap();
        assert_eq!(subject_any.len(), 2);
    }
}

#[cfg(test)]
mod parity {
    use serde_json::Value;

    fn fixtures() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
    }

    /// Границы эпизодов должны совпадать с сохранёнными эталонными окнами.
    #[test]
    fn matches_golden_episode_windows() {
        let dir = fixtures();
        let events: Vec<Value> = serde_json::from_str(
            &std::fs::read_to_string(dir.join("episode_events.json")).unwrap(),
        )
        .unwrap();
        let golden: Vec<Value> = serde_json::from_str(
            &std::fs::read_to_string(dir.join("episode_windows.json")).unwrap(),
        )
        .unwrap();
        let planned = super::plan(events, 0.0, 600.0).unwrap();
        assert_eq!(planned.len(), golden.len(), "число эпизодов");
        for (got, want) in planned.iter().zip(golden.iter()) {
            let got_window = got["window"].as_array().unwrap();
            let want_window = want["window"].as_array().unwrap();
            for i in 0..2 {
                let g = got_window[i].as_f64().unwrap();
                let w = want_window[i].as_f64().unwrap();
                assert!((g - w).abs() < 1e-3, "окно {i}: {g} != {w}");
            }
            let got_deaths: Vec<f64> = got["deaths"]
                .as_array()
                .unwrap()
                .iter()
                .map(|d| d["t"].as_f64().unwrap())
                .collect();
            let want_deaths: Vec<f64> = want["deaths"]
                .as_array()
                .unwrap()
                .iter()
                .map(|d| d.as_f64().unwrap())
                .collect();
            assert_eq!(got_deaths, want_deaths, "смерти в эпизоде");
        }
    }
}
