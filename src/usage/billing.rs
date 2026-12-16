//! Owner-entered offline billing assumptions. No billing service is contacted.
use super::ledger::Store;
use super::rates::{Cost, Price, PromptTier, Rates};
use crate::atomic;
use anyhow::{Result, bail};
use chrono::{DateTime, Duration, FixedOffset, NaiveDate, NaiveDateTime, Timelike, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Billing {
    pub version: u32,
    #[serde(default)]
    pub profiles: BTreeMap<String, ProfileBilling>,
}
#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ProfileBilling {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<Plan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate: Option<Rate>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub limit_resets: Vec<LimitReset>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LimitReset {
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
}
pub fn parse_reset_bracket(
    input: Option<&str>,
    now: DateTime<Utc>,
    offset: FixedOffset,
) -> Result<LimitReset> {
    let bracket = if let Some(input) = input {
        if let Ok(date) = NaiveDate::parse_from_str(input, "%Y-%m-%d") {
            if date > now.with_timezone(&offset).date_naive() {
                bail!("reset date is in the future")
            }
            let next = date
                .succ_opt()
                .ok_or_else(|| anyhow::anyhow!("invalid reset date"))?;
            let from = date
                .and_hms_opt(0, 0, 0)
                .unwrap()
                .and_local_timezone(offset)
                .single()
                .ok_or_else(|| anyhow::anyhow!("invalid reset date"))?
                .to_utc();
            let to = next
                .and_hms_opt(0, 0, 0)
                .unwrap()
                .and_local_timezone(offset)
                .single()
                .ok_or_else(|| anyhow::anyhow!("invalid reset date"))?
                .to_utc();
            LimitReset { from, to }
        } else {
            let minute = NaiveDateTime::parse_from_str(input, "%Y-%m-%d %H:%M").map_err(|_| {
                anyhow::anyhow!("reset time must be YYYY-MM-DD or YYYY-MM-DD HH:MM")
            })?;
            let at = minute
                .and_local_timezone(offset)
                .single()
                .ok_or_else(|| anyhow::anyhow!("invalid reset time"))?
                .to_utc();
            LimitReset { from: at, to: at }
        }
    } else {
        let at = now
            .with_timezone(&offset)
            .with_second(0)
            .unwrap()
            .with_nanosecond(0)
            .unwrap()
            .to_utc();
        LimitReset { from: at, to: at }
    };
    if bracket.from > now {
        bail!("reset date is in the future")
    }
    Ok(bracket)
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub label: String,
    pub fee_usd: f64,
}
pub fn set_plan(entry: &mut ProfileBilling, fee_usd: f64, label: Option<String>) {
    let label = label
        .or_else(|| entry.plan.as_ref().map(|plan| plan.label.clone()))
        .unwrap_or_else(|| "Plan".into());
    entry.plan = Some(Plan { label, fee_usd });
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Rate {
    #[serde(default)]
    pub model_prefixes: Vec<String>,
    #[serde(flatten)]
    pub price: RatePrice,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RatePrice {
    Flat { flat: f64 },
    PerType(Price),
}
pub fn valid_amount(value: f64) -> Result<f64> {
    if value.is_finite() && (0.0..=1_000_000.0).contains(&value) {
        Ok(value)
    } else {
        bail!("amount must be finite and between 0 and 1000000")
    }
}
fn valid_prefix(prefix: &str) -> bool {
    (1..=64).contains(&prefix.len()) && prefix.bytes().all(|b| (32..=126).contains(&b))
}
impl Billing {
    pub fn validate(&self, now: DateTime<Utc>) -> Result<()> {
        if self.version != 1 {
            bail!("unsupported billing version")
        }
        for entry in self.profiles.values() {
            if let Some(plan) = &entry.plan {
                if !(1..=20).contains(&plan.label.chars().count())
                    || !plan.label.chars().all(|c| !c.is_control())
                {
                    bail!("plan label must have 1–20 printable characters")
                }
                valid_amount(plan.fee_usd)?;
            }
            if let Some(rate) = &entry.rate {
                if !rate.model_prefixes.iter().all(|p| valid_prefix(p)) {
                    bail!("model prefix must have 1–64 printable ASCII characters")
                }
                match &rate.price {
                    RatePrice::Flat { flat } => {
                        valid_amount(*flat)?;
                    }
                    RatePrice::PerType(p) => {
                        for x in [
                            p.input,
                            p.output,
                            p.cache_write_5m,
                            p.cache_write_1h,
                            p.cache_read,
                        ] {
                            valid_amount(x)?;
                        }
                    }
                }
            }
            for reset in &entry.limit_resets {
                if reset.from > reset.to || reset.to - reset.from > Duration::hours(48) {
                    bail!("reset bracket must be ordered and at most 48 h")
                }
                if reset.from > now {
                    bail!("reset date is in the future")
                }
            }
            if entry
                .limit_resets
                .windows(2)
                .any(|pair| pair[0].from > pair[1].from)
            {
                bail!("limit resets must be sorted by start")
            }
        }
        Ok(())
    }
}
pub fn read(dir: &Path, now: DateTime<Utc>) -> Result<Billing> {
    read_inner(dir, now).map_err(|error| anyhow::anyhow!("billing.json: {error}"))
}
fn read_inner(dir: &Path, now: DateTime<Utc>) -> Result<Billing> {
    let path = dir.join("billing.json");
    if !path.exists() {
        return Ok(Billing {
            version: 1,
            ..Billing::default()
        });
    }
    let raw: serde_json::Value = serde_json::from_slice(&fs::read(path)?)?;
    if let Some(profiles) = raw.get("profiles").and_then(|v| v.as_object()) {
        for entry in profiles.values() {
            if let Some(rate) = entry.get("rate").and_then(|v| v.as_object()) {
                let allowed = [
                    "model_prefixes",
                    "flat",
                    "input",
                    "output",
                    "cache_write_5m",
                    "cache_write_1h",
                    "cache_read",
                ];
                if rate.keys().any(|key| !allowed.contains(&key.as_str())) {
                    bail!("unknown billing rate field")
                }
                if rate.contains_key("flat")
                    && rate.keys().any(|key| allowed[2..].contains(&key.as_str()))
                {
                    bail!("flat conflicts with per-type rates")
                }
            }
        }
    }
    let billing: Billing = serde_json::from_value(raw)?;
    billing.validate(now)?;
    Ok(billing)
}
pub fn edit<F>(store: &Store, now: DateTime<Utc>, change: F) -> Result<()>
where
    F: FnOnce(&mut Billing) -> Result<()>,
{
    let Some(_lock) = store.try_lock()? else {
        bail!("usage store busy; try again")
    };
    let mut billing = read(&store.dir, now)?;
    let before = serde_json::to_value(&billing)?;
    change(&mut billing)?;
    remove_empty_profiles(&mut billing);
    billing.validate(now)?;
    write_if_changed(&store.dir, before, &billing)
}
fn remove_empty_profiles(billing: &mut Billing) {
    billing.profiles.retain(|_, entry| {
        entry.plan.is_some() || entry.rate.is_some() || !entry.limit_resets.is_empty()
    });
}
fn write_if_changed(dir: &Path, before: serde_json::Value, billing: &Billing) -> Result<()> {
    if serde_json::to_value(billing)? == before {
        return Ok(());
    }
    atomic::write_private(
        &dir.join("billing.json"),
        &serde_json::to_vec_pretty(billing)?,
    )
}
pub fn purge(store: &Store, profile: &str) -> Result<()> {
    let now = Utc::now();
    let Some(_lock) = store.try_lock()? else {
        bail!("usage store busy; try again")
    };
    // Known-bad: purging ledger rows before refusing a malformed billing.json.
    let mut billing = read(&store.dir, now)?;
    let before = serde_json::to_value(&billing)?;
    let history_path = store.dir.join("limits.jsonl");
    let retained = if history_path.exists() {
        let raw =
            fs::read(&history_path).map_err(|error| anyhow::anyhow!("limits.jsonl: {error}"))?;
        let mut kept = Vec::with_capacity(raw.len());
        for line in raw.split_inclusive(|byte| *byte == b'\n') {
            let belongs_to_profile = serde_json::from_slice::<super::metrics::LimitRow>(line)
                .is_ok_and(|row| row.profile == profile);
            if !belongs_to_profile {
                kept.extend_from_slice(line);
            }
        }
        Some((raw, kept))
    } else {
        None
    };
    store.purge_profile_locked(profile)?;
    if let Some((raw, retained)) = retained
        && raw != retained
    {
        atomic::write_private(&history_path, &retained)
            .map_err(|error| anyhow::anyhow!("limits.jsonl: {error}"))?;
    }
    billing.profiles.remove(profile);
    remove_empty_profiles(&mut billing);
    write_if_changed(&store.dir, before, &billing)
}

pub fn price_tokens(
    input: u64,
    output: u64,
    write5: u64,
    write1: u64,
    read: u64,
    price: &Price,
) -> Cost {
    let amount = |tokens: u64, rate: f64| tokens as f64 * rate / 1_000_000.0;
    Cost {
        input: amount(input, price.input),
        output: amount(output, price.output),
        cache_write_5m: amount(write5, price.cache_write_5m),
        cache_write_1h: amount(write1, price.cache_write_1h),
        cache_read: amount(read, price.cache_read),
    }
}
pub fn price(
    model: &str,
    speed: Option<&str>,
    prompt_tier: Option<PromptTier>,
    tokens: [u64; 5],
    rates: &Rates,
    entry: Option<&ProfileBilling>,
    per_token: bool,
) -> (Option<f64>, Option<f64>) {
    let list = rates
        .price_for(model, speed, prompt_tier)
        .map(|p| price_tokens(tokens[0], tokens[1], tokens[2], tokens[3], tokens[4], p).total());
    let spend = if per_token {
        entry
            .and_then(|e| e.rate.as_ref())
            .filter(|r| {
                r.model_prefixes.is_empty() || r.model_prefixes.iter().any(|p| model.starts_with(p))
            })
            .map(|r| match &r.price {
                RatePrice::Flat { flat } => tokens.iter().sum::<u64>() as f64 * flat / 1_000_000.0,
                RatePrice::PerType(p) => {
                    price_tokens(tokens[0], tokens[1], tokens[2], tokens[3], tokens[4], p).total()
                }
            })
            .or(list)
    } else {
        None
    };
    (list, spend)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::ledger::Source;
    use crate::usage::rates;
    #[test]
    fn per_type_rate_charges_all_five_kinds_and_fast_uses_fast_list_price() {
        // Known-bads: returning list price for a per-type spend and pricing fast as standard.
        let entry = ProfileBilling {
            rate: Some(Rate {
                model_prefixes: vec!["acme/".into()],
                price: RatePrice::PerType(Price {
                    input: 1.0,
                    output: 2.0,
                    cache_write_5m: 3.0,
                    cache_write_1h: 4.0,
                    cache_read: 5.0,
                }),
            }),
            ..Default::default()
        };
        let (list, spend) = price(
            "acme/m",
            None,
            None,
            [1_000_000; 5],
            &rates::seed(),
            Some(&entry),
            true,
        );
        assert_eq!(list, None);
        assert_eq!(spend, Some(15.0));
        let mut rates = rates::seed();
        let standard = rates.models["claude-opus-5"].standard.clone();
        let mut fast = standard.clone();
        fast.input = 9.0;
        rates.models.get_mut("claude-opus-5").unwrap().fast = Some(fast);
        assert_eq!(
            price(
                "claude-opus-5",
                Some("fast"),
                None,
                [1_000_000, 0, 0, 0, 0],
                &rates,
                None,
                false
            )
            .0,
            Some(9.0)
        );
        rates.models.get_mut("claude-opus-5").unwrap().fast = None;
        assert_eq!(
            price(
                "claude-opus-5",
                Some("fast"),
                None,
                [1_000_000, 0, 0, 0, 0],
                &rates,
                None,
                false
            )
            .0,
            None
        );
    }
    #[test]
    fn strict_profile_and_rate_shapes_refuse_unknown_or_mixed_fields() {
        // Known-bads: ignoring an unknown profile field or letting the flat arm absorb per-type fields.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("billing.json");
        let now = DateTime::parse_from_rfc3339("2030-01-01T00:00:00Z")
            .unwrap()
            .to_utc();
        fs::write(&path, r#"{"version":1,"profiles":{"p":{"unknown":1}}}"#).unwrap();
        assert!(read(tmp.path(), now).is_err());
        fs::write(
            &path,
            r#"{"version":1,"profiles":{"p":{"rate":{"flat":1,"input":2}}}}"#,
        )
        .unwrap();
        assert!(read(tmp.path(), now).is_err());
    }
    #[test]
    fn prefixes_and_amount_boundaries_are_strict() {
        // Known-bads: accepting an empty or 65-character prefix, a 21-character label, or >$1M.
        let now = DateTime::parse_from_rfc3339("2030-01-01T00:00:00Z")
            .unwrap()
            .to_utc();
        assert_eq!(valid_amount(1_000_000.0).unwrap(), 1_000_000.0);
        assert!(valid_amount(1_000_000.01).is_err());
        for prefix in ["".to_string(), "x".repeat(65)] {
            let entry = ProfileBilling {
                rate: Some(Rate {
                    model_prefixes: vec![prefix],
                    price: RatePrice::Flat { flat: 1.0 },
                }),
                ..Default::default()
            };
            let billing = Billing {
                version: 1,
                profiles: BTreeMap::from([("p".into(), entry)]),
            };
            assert!(billing.validate(now).is_err());
        }
        let billing = Billing {
            version: 1,
            profiles: BTreeMap::from([(
                "p".into(),
                ProfileBilling {
                    plan: Some(Plan {
                        label: "x".repeat(21),
                        fee_usd: 20.0,
                    }),
                    ..Default::default()
                },
            )]),
        };
        assert!(billing.validate(now).is_err());
    }
    #[test]
    fn plan_fee_change_keeps_existing_label() {
        // Known-bad: changing only a fee resets an existing label to Plan.
        let mut entry = ProfileBilling::default();
        set_plan(&mut entry, 20.0, Some("Pro".into()));
        set_plan(&mut entry, 25.0, None);
        assert_eq!(entry.plan.as_ref().unwrap().label, "Pro");
        assert_eq!(entry.plan.as_ref().unwrap().fee_usd, 25.0);
        let mut new = ProfileBilling::default();
        set_plan(&mut new, 1.0, None);
        assert_eq!(new.plan.unwrap().label, "Plan");
    }
    #[test]
    fn purge_validates_billing_first_and_removes_limit_history() {
        // Known-bad: purging ledger rows before a malformed billing.json is refused,
        // or leaving a removed profile's capacity history behind.
        let tmp = tempfile::tempdir().unwrap();
        let usage = tmp.path().join("usage");
        let mut sources = Vec::new();
        for name in ["p", "q"] {
            let profile = tmp.path().join(name);
            let project = profile.join("projects/demo");
            fs::create_dir_all(&project).unwrap();
            fs::write(
                project.join("a.jsonl"),
                format!(
                    "{}\n",
                    serde_json::json!({"type":"assistant","timestamp":"2030-01-01T12:05:00Z",
                    "sessionId":format!("session-{name}"),"requestId":format!("req-{name}"),
                    "message":{"id":format!("msg-{name}"),"model":"claude-opus-5",
                        "usage":{"input_tokens":10}}})
                ),
            )
            .unwrap();
            sources.push(Source {
                profile: name.into(),
                directory: profile,
            });
        }
        let store = Store::new(usage.clone(), sources);
        store.ingest().unwrap();
        assert_eq!(store.load().unwrap().requests.len(), 2);
        let history_path = usage.join("limits.jsonl");
        let history = ["p", "q"]
            .iter()
            .map(|name| {
                serde_json::json!({
                    "profile":name,"fetched_at":"2030-01-03T00:00:00Z",
                    "weekly":{"percent":50,"resets_at":"2030-01-08T00:00:00Z"}
                })
                .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        fs::write(&history_path, &history).unwrap();
        fs::write(usage.join("billing.json"), b"{bad").unwrap();
        let ledger_before = serde_json::to_vec(&store.load().unwrap().requests).unwrap();
        let error = purge(&store, "p").unwrap_err().to_string();
        assert!(error.contains("billing.json"), "{error}");
        assert_eq!(
            serde_json::to_vec(&store.load().unwrap().requests).unwrap(),
            ledger_before
        );
        assert_eq!(fs::read_to_string(&history_path).unwrap(), history);
        assert_eq!(fs::read(usage.join("billing.json")).unwrap(), b"{bad");
        let valid = Billing {
            version: 1,
            profiles: BTreeMap::from([
                (
                    "p".into(),
                    ProfileBilling {
                        plan: Some(Plan {
                            label: "P".into(),
                            fee_usd: 1.0,
                        }),
                        ..Default::default()
                    },
                ),
                (
                    "q".into(),
                    ProfileBilling {
                        plan: Some(Plan {
                            label: "Q".into(),
                            fee_usd: 1.0,
                        }),
                        ..Default::default()
                    },
                ),
            ]),
        };
        fs::write(
            usage.join("billing.json"),
            serde_json::to_vec(&valid).unwrap(),
        )
        .unwrap();
        purge(&store, "p").unwrap();
        assert_eq!(
            store
                .load()
                .unwrap()
                .requests
                .iter()
                .map(|r| r.profile.as_str())
                .collect::<Vec<_>>(),
            vec!["q"]
        );
        assert_eq!(
            super::super::metrics::history(&usage)
                .iter()
                .map(|r| r.profile.as_str())
                .collect::<Vec<_>>(),
            vec!["q"]
        );
        let remaining = read(&usage, Utc::now()).unwrap();
        assert!(!remaining.profiles.contains_key("p"));
        assert!(remaining.profiles.contains_key("q"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(usage.join("billing.json"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }
    #[test]
    fn purge_keeps_unparseable_history_bytes_and_other_profiles_in_order() {
        // Known-bads: a torn line aborting purge, or silently dropping that line.
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::new(tmp.path().to_path_buf(), vec![]);
        let row = |profile| {
            serde_json::json!({"profile":profile,"fetched_at":"2030-01-03T00:00:00Z",
                "weekly":{"percent":50,"resets_at":"2030-01-08T00:00:00Z"}})
            .to_string()
        };
        let path = tmp.path().join("limits.jsonl");
        let torn = b"{torn\r\n\xff";
        let mut raw = format!("{}\n", row("p")).into_bytes();
        raw.extend_from_slice(torn);
        raw.extend_from_slice(format!("\n{}\r\n", row("q")).as_bytes());
        fs::write(&path, raw).unwrap();
        purge(&store, "p").unwrap();
        let mut expected = torn.to_vec();
        expected.extend_from_slice(format!("\n{}\r\n", row("q")).as_bytes());
        assert_eq!(fs::read(&path).unwrap(), expected);
    }
    #[test]
    fn purge_without_matching_history_keeps_history_bytes_and_mtime() {
        // Known-bad: rewriting unchanged limits.jsonl during an unrelated purge.
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::new(tmp.path().to_path_buf(), vec![]);
        let path = tmp.path().join("limits.jsonl");
        let original = b"{\"profile\":\"q\",\"fetched_at\":\"2030-01-03T00:00:00Z\",\"weekly\":{\"percent\":50,\"resets_at\":\"2030-01-08T00:00:00Z\"}}\r\n";
        fs::write(&path, original).unwrap();
        let before = fs::metadata(&path).unwrap().modified().unwrap();
        #[cfg(unix)]
        let inode = {
            use std::os::unix::fs::MetadataExt;
            fs::metadata(&path).unwrap().ino()
        };
        purge(&store, "p").unwrap();
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), before);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
        }
    }
    #[test]
    fn unreadable_history_names_file_and_preserves_ledger_and_billing() {
        // Known-bad: an unnamed limits.jsonl read error, or purging before that error.
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("profile");
        let project = profile.join("projects/demo");
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join("a.jsonl"),
            serde_json::json!({
                "type":"assistant","timestamp":"2030-01-01T12:05:00Z","sessionId":"s",
                "requestId":"r","message":{"id":"m","model":"claude-opus-5",
                    "usage":{"input_tokens":10}}
            })
            .to_string()
                + "\n",
        )
        .unwrap();
        let store = Store::new(
            tmp.path().join("usage"),
            vec![Source {
                profile: "p".into(),
                directory: profile,
            }],
        );
        store.ingest().unwrap();
        let ledger_before = serde_json::to_vec(&store.load().unwrap().requests).unwrap();
        let billing_path = store.dir.join("billing.json");
        fs::write(
            &billing_path,
            serde_json::json!({"version":1,"profiles":{"p":{
            "plan":{"label":"P","fee_usd":1.0}}}})
            .to_string(),
        )
        .unwrap();
        let billing_before = fs::read(&billing_path).unwrap();
        fs::create_dir(store.dir.join("limits.jsonl")).unwrap();
        let error = purge(&store, "p").unwrap_err().to_string();
        assert!(error.contains("limits.jsonl"), "{error}");
        assert_eq!(
            serde_json::to_vec(&store.load().unwrap().requests).unwrap(),
            ledger_before
        );
        assert_eq!(fs::read(&billing_path).unwrap(), billing_before);
    }
    #[test]
    fn empty_billing_edits_and_unrelated_purge_do_not_write_settings() {
        // Known-bad: unconditional billing.json writes, including empty profile entries.
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::new(tmp.path().to_path_buf(), vec![]);
        let path = tmp.path().join("billing.json");
        let now = DateTime::parse_from_rfc3339("2030-01-08T00:00:00Z")
            .unwrap()
            .to_utc();
        for clear in [0, 1, 2] {
            edit(&store, now, |billing| {
                let entry = billing.profiles.entry("p".into()).or_default();
                match clear {
                    0 => {
                        entry.limit_resets.pop();
                    }
                    1 => entry.plan = None,
                    _ => entry.rate = None,
                }
                Ok(())
            })
            .unwrap();
            assert!(!path.exists(), "no-op {clear} created billing.json");
        }
        purge(&store, "p").unwrap();
        assert!(!path.exists(), "unrelated purge created billing.json");

        let make_plan = |label: &str| ProfileBilling {
            plan: Some(Plan {
                label: label.into(),
                fee_usd: 1.0,
            }),
            ..Default::default()
        };
        edit(&store, now, |billing| {
            billing.profiles.insert("p".into(), make_plan("P"));
            billing.profiles.insert("q".into(), make_plan("Q"));
            Ok(())
        })
        .unwrap();
        let before = fs::read(&path).unwrap();
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        #[cfg(unix)]
        let inode = {
            use std::os::unix::fs::MetadataExt;
            fs::metadata(&path).unwrap().ino()
        };
        edit(&store, now, |billing| {
            billing.profiles.get_mut("p").unwrap().rate = None;
            Ok(())
        })
        .unwrap();
        purge(&store, "absent").unwrap();
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), modified);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
        }
        edit(&store, now, |billing| {
            billing.profiles.get_mut("p").unwrap().plan = None;
            Ok(())
        })
        .unwrap();
        let after = read(tmp.path(), now).unwrap();
        assert!(!after.profiles.contains_key("p"));
        assert_eq!(after.profiles["q"].plan.as_ref().unwrap().label, "Q");
        edit(&store, now, |billing| {
            billing.profiles.insert(
                "r".into(),
                ProfileBilling {
                    rate: Some(Rate {
                        model_prefixes: vec![],
                        price: RatePrice::Flat { flat: 1.0 },
                    }),
                    ..Default::default()
                },
            );
            Ok(())
        })
        .unwrap();
        edit(&store, now, |billing| {
            billing.profiles.get_mut("r").unwrap().rate = None;
            Ok(())
        })
        .unwrap();
        let after_rate = read(tmp.path(), now).unwrap();
        assert!(!after_rate.profiles.contains_key("r"));
        assert!(after_rate.profiles.contains_key("q"));
    }
    #[test]
    fn flat_rate_prices_all_five_kinds_without_list_multipliers() {
        // Known-bad: applying list-price cache multipliers to a flat gateway rate.
        let entry = ProfileBilling {
            rate: Some(Rate {
                model_prefixes: vec!["acme/".into()],
                price: RatePrice::Flat { flat: 1.0 },
            }),
            ..Default::default()
        };
        let (list, spend) = price(
            "acme/claude-x.5",
            None,
            None,
            [1_000_000; 5],
            &rates::seed(),
            Some(&entry),
            true,
        );
        assert!(list.is_none());
        assert_eq!(spend, Some(5.0));
    }
    #[test]
    fn prefix_scoping_preserves_list_price_for_direct_models() {
        // Known-bad: charging the flat gateway rate on an unprefixed model.
        let entry = ProfileBilling {
            rate: Some(Rate {
                model_prefixes: vec!["acme/".into()],
                price: RatePrice::Flat { flat: 1.0 },
            }),
            ..Default::default()
        };
        let rates = rates::seed();
        let (list, spend) = price(
            "claude-opus-5",
            None,
            None,
            [1_000_000, 0, 0, 0, 0],
            &rates,
            Some(&entry),
            true,
        );
        assert_eq!(list, Some(5.0));
        assert_eq!(spend, list);
        assert_eq!(
            price(
                "acme/haiku",
                None,
                None,
                [1_000_000, 0, 0, 0, 0],
                &rates,
                Some(&entry),
                true
            )
            .1,
            Some(1.0)
        );
    }
    #[test]
    fn plan_has_no_per_request_spend_and_unknown_fields_are_rejected() {
        // Known-bad: summing list value into a subscription bill or dropping unknown settings.
        let rates = rates::seed();
        let (list, spend) = price(
            "claude-opus-5",
            None,
            None,
            [1_000_000, 0, 0, 0, 0],
            &rates,
            None,
            false,
        );
        assert_eq!(list, Some(5.0));
        assert_eq!(spend, None);
        let tmp = tempfile::tempdir().unwrap();
        fs::write(
            tmp.path().join("billing.json"),
            r#"{"version":1,"profiles":{"p":{"rate":{"flat":1,"unknown":2}}}}"#,
        )
        .unwrap();
        assert!(
            read(
                tmp.path(),
                DateTime::parse_from_rfc3339("2030-01-01T00:00:00Z")
                    .unwrap()
                    .to_utc()
            )
            .is_err()
        );
    }
    #[test]
    fn flat_and_per_type_rates_roundtrip_with_strict_fields() {
        // Known-bad: flattening an untagged rate writes JSON that the next edit cannot read.
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::new(tmp.path().to_path_buf(), vec![]);
        let today = DateTime::parse_from_rfc3339("2030-01-01T00:00:00Z")
            .unwrap()
            .to_utc();
        edit(&store, today, |b| {
            b.profiles.insert(
                "flat".into(),
                ProfileBilling {
                    rate: Some(Rate {
                        model_prefixes: vec!["acme/".into()],
                        price: RatePrice::Flat { flat: 1.0 },
                    }),
                    ..Default::default()
                },
            );
            Ok(())
        })
        .unwrap();
        assert!(
            read(tmp.path(), today).unwrap().profiles["flat"]
                .rate
                .is_some()
        );
        edit(&store, today, |b| {
            b.profiles.insert(
                "typed".into(),
                ProfileBilling {
                    rate: Some(Rate {
                        model_prefixes: vec![],
                        price: RatePrice::PerType(Price {
                            input: 1.0,
                            output: 2.0,
                            cache_write_5m: 3.0,
                            cache_write_1h: 4.0,
                            cache_read: 5.0,
                        }),
                    }),
                    ..Default::default()
                },
            );
            Ok(())
        })
        .unwrap();
        assert_eq!(read(tmp.path(), today).unwrap().profiles.len(), 2);
    }
    #[test]
    fn private_write_preserves_other_profiles_and_busy_lock_refuses() {
        // Known-bad: a world-readable file, dropping another entry, or waiting on a busy lock.
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::new(tmp.path().to_path_buf(), vec![]);
        let today = DateTime::parse_from_rfc3339("2030-01-01T00:00:00Z")
            .unwrap()
            .to_utc();
        edit(&store, today, |b| {
            b.profiles.insert(
                "a".into(),
                ProfileBilling {
                    plan: Some(Plan {
                        label: "A".into(),
                        fee_usd: 1.0,
                    }),
                    ..Default::default()
                },
            );
            Ok(())
        })
        .unwrap();
        edit(&store, today, |b| {
            b.profiles.insert(
                "b".into(),
                ProfileBilling {
                    plan: Some(Plan {
                        label: "B".into(),
                        fee_usd: 1.0,
                    }),
                    ..Default::default()
                },
            );
            Ok(())
        })
        .unwrap();
        assert_eq!(read(tmp.path(), today).unwrap().profiles.len(), 2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(tmp.path().join("billing.json"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        let lock = store.try_lock().unwrap().unwrap();
        assert!(
            edit(&store, today, |_| Ok(()))
                .unwrap_err()
                .to_string()
                .contains("busy")
        );
        drop(lock);
    }
}

#[cfg(test)]
mod validation_tests {
    use super::*;
    #[test]
    fn invalid_amounts_are_refused() {
        // Known-bad: accepting NaN or negative dollars in billing settings.
        assert!(valid_amount(f64::NAN).is_err());
        assert!(valid_amount(-1.0).is_err());
    }
    #[test]
    fn removed_topups_are_rejected_on_read() {
        // Known-bad: accepting the removed top_ups field in billing.json.
        let tmp = tempfile::tempdir().unwrap();
        fs::write(
            tmp.path().join("billing.json"),
            r#"{"version":1,"profiles":{"p":{"top_ups":[{"date":"2030-01-01","usd":1.0}]}}}"#,
        )
        .unwrap();
        assert!(
            read(
                tmp.path(),
                DateTime::parse_from_rfc3339("2030-01-02T00:00:00Z")
                    .unwrap()
                    .to_utc()
            )
            .is_err()
        );
    }
    #[test]
    fn limit_resets_are_strict_on_read() {
        // Known-bads: admitting >48 h, reversed, unsorted or unknown-field reset brackets.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("billing.json");
        let now = DateTime::parse_from_rfc3339("2030-01-10T00:00:00Z")
            .unwrap()
            .to_utc();
        let reset = |from: &str, to: &str| serde_json::json!({"from":from,"to":to});
        let cases = [
            vec![reset("2030-01-01T00:00:00Z", "2030-01-03T00:01:00Z")],
            vec![reset("2030-01-03T00:00:00Z", "2030-01-02T00:00:00Z")],
            vec![
                reset("2030-01-04T00:00:00Z", "2030-01-04T00:00:00Z"),
                reset("2030-01-02T00:00:00Z", "2030-01-02T00:00:00Z"),
            ],
            vec![serde_json::json!({"from":"2030-01-02T00:00:00Z",
                "to":"2030-01-02T00:00:00Z","extra":true})],
        ];
        for resets in cases {
            fs::write(
                &path,
                serde_json::json!({"version":1,"profiles":{"p":{"limit_resets":resets}}})
                    .to_string(),
            )
            .unwrap();
            let error = read(tmp.path(), now).unwrap_err().to_string();
            assert!(error.contains("billing.json"), "{error}");
        }
    }
}
