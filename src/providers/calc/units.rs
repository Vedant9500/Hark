use super::util::format_number;
use crate::providers::fx::is_currency;
use crate::providers::{Action, ConversionView, ResultKind, SearchResult};
use once_cell::sync::Lazy;
use regex::Regex;

pub(crate) static RE_CONVERT: Lazy<Regex> = Lazy::new(|| {
    Regex::new(concat!(
        r"(?i)^\s*([+-]?\d+(?:\.\d+)?(?:/\d+)?(?:\s*(?:thousands?|millions?|billions?|trillions?|hundreds?|mil|bn|tn|lakh|lac|lacs|crore|crores|cr|crs|k))?)\s*",
        r"([a-zA-Z°²³/µμ/]+(?:\^[23])?)\s+",
        r"(?:to|in|as|->|→)\s+",
        r"([a-zA-Z°²³/µμ/]+(?:\^[23])?)?\s*$",
    ))
    .unwrap()
});

// Incomplete: "10kg to pou" / "10 kg to" (target optional/partial)
pub(crate) static RE_CONVERT_PARTIAL: Lazy<Regex> = Lazy::new(|| {
    Regex::new(concat!(
        r"(?i)^\s*([+-]?\d+(?:\.\d+)?(?:/\d+)?(?:\s*(?:thousands?|millions?|billions?|trillions?|hundreds?|mil|bn|tn|lakh|lac|lacs|crore|crores|cr|crs|k))?)\s*",
        r"([a-zA-Z°²³/µμ/]+(?:\^[23])?)\s+",
        r"(to|in|as|->|→)\s*",
        r"([a-zA-Z°²³/µμ/]*)\s*$",
    ))
    .unwrap()
});

pub(crate) fn try_conversion(q: &str) -> Option<SearchResult> {
    let caps = RE_CONVERT.captures(q)?;
    let (value, from) = split_amount_unit(caps.get(1)?.as_str(), caps.get(2)?.as_str())?;
    let to_raw = caps.get(3)?.as_str();
    if to_raw.is_empty() {
        return None;
    }
    // Skip pure currency pairs (handled by FX)
    if is_currency(&from) && is_currency(to_raw) {
        return None;
    }
    let to = resolve_unit(to_raw)?;
    unit_result(value, &from, &to)
}

/// Predict incomplete targets: `10kg to pou` → pounds, `100m to ki` → km.
///
/// One result per predicted target, best first. Scores strictly decrease
/// with rank — the UI derives its picker-wheel position from that. Row 0
/// renders as the fixed hero card; ↓/↑ wheels the other targets through it.
pub(crate) fn try_conversion_predict(q: &str) -> Option<Vec<SearchResult>> {
    let caps = RE_CONVERT_PARTIAL.captures(q)?;
    let (value, from) = split_amount_unit(caps.get(1)?.as_str(), caps.get(2)?.as_str())?;
    let to_prefix = caps.get(4).map(|m| m.as_str()).unwrap_or("").trim();

    // Don't steal currency queries
    if is_currency(&from) {
        return None;
    }
    // Exact unit already handled
    if !to_prefix.is_empty() && resolve_unit(to_prefix).is_some() {
        return None;
    }

    let from_cat: &'static str = match to_base(&from) {
        Some((_, c)) => c,
        None if matches!(from.as_str(), "c" | "f" | "k") => "temperature",
        None => return None,
    };
    let mut targets = predict_units(to_prefix, from_cat, &from);
    if targets.is_empty() {
        return None;
    }
    targets.truncate(4);

    let mut out = Vec::new();
    for (i, to) in targets.into_iter().enumerate() {
        if let Some(mut r) = unit_result(value, &from, &to) {
            // Rank best prediction first.
            r.score = 10_000 - (i as i64 * 10);
            out.push(r);
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Bare temperature with no target (`100f`, `30c`): convert to the home
/// default (C in India, F in the US).
/// Other categories already render bare base-value cards via unitmath, so
/// claiming them here would only duplicate that lane — temperature is the
/// one bare gap (unitmath has no temperature support).
/// Glued magnitudes (`10k`) are refused so math/finance keep pure numbers.
pub(crate) fn try_unit_home(q: &str) -> Option<SearchResult> {
    static RE: Lazy<Regex> = Lazy::new(|| {
        Regex::new(r"(?i)^\s*([+-]?\d+(?:\.\d+)?(?:/\d+)?)(\s*)([a-zA-Z°²³/µμ/]+(?:\^[23])?)\s*$")
            .unwrap()
    });
    let caps = RE.captures(q)?;
    let num_raw = caps.get(1)?.as_str();
    let sep = caps.get(2)?.as_str();
    let unit_raw = caps.get(3)?.as_str();
    // `10k` = ten thousand (math), `10 k` = ten kelvin: a glued
    // magnitude word never reads as a unit here.
    if sep.is_empty() && is_magnitude_word(unit_raw) {
        return None;
    }
    // Bare single-letter m/b/t stay silent (meters vs minutes/million…):
    // same ambiguity rule as unitmath's bare_value_card.
    if unit_raw.eq_ignore_ascii_case("m")
        || unit_raw.eq_ignore_ascii_case("b")
        || unit_raw.eq_ignore_ascii_case("t")
    {
        return None;
    }
    let value = super::util::parse_qty_number(num_raw.trim())?;
    let from = resolve_unit(unit_raw)?;
    // Temperature-only (see doc comment): unitmath owns every other bare lane.
    if !matches!(from.as_str(), "c" | "f" | "k") {
        return None;
    }
    let category = "temperature";
    let home = super::home::home_prefs();
    let to = home_default_unit(category, &from, home.metric, home.temp)?;
    if to == from {
        return None;
    }
    let mut r = unit_result(value, &from, to)?;
    r.score = 9_900;
    Some(r)
}

/// Words that read as magnitudes when glued to a number (`10k`, `5cr`).
/// Single `m`/`b`/`t` are units (meters/bytes/tonnes), never magnitudes here.
fn is_magnitude_word(w: &str) -> bool {
    w.eq_ignore_ascii_case("k")
        || w.eq_ignore_ascii_case("l")
        || w.eq_ignore_ascii_case("cr")
        || w.eq_ignore_ascii_case("crs")
        || w.eq_ignore_ascii_case("lac")
        || w.eq_ignore_ascii_case("lacs")
        || w.eq_ignore_ascii_case("lakh")
        || w.eq_ignore_ascii_case("lakhs")
        || w.eq_ignore_ascii_case("mil")
        || w.eq_ignore_ascii_case("bn")
        || w.eq_ignore_ascii_case("tn")
        || w.eq_ignore_ascii_case("thousand")
        || w.eq_ignore_ascii_case("thousands")
        || w.eq_ignore_ascii_case("million")
        || w.eq_ignore_ascii_case("millions")
        || w.eq_ignore_ascii_case("billion")
        || w.eq_ignore_ascii_case("billions")
        || w.eq_ignore_ascii_case("trillion")
        || w.eq_ignore_ascii_case("trillions")
        || w.eq_ignore_ascii_case("hundred")
        || w.eq_ignore_ascii_case("hundreds")
        || w.eq_ignore_ascii_case("crore")
        || w.eq_ignore_ascii_case("crores")
}

/// Home default target per category, never equal to `from`.
/// Metric homes land on SI-ish units, imperial homes on US customary;
/// small units step to a readable neighbor rather than a silly extreme
/// (`10in` → cm, not km).
pub(crate) fn home_default_unit(
    category: &str,
    from: &str,
    metric: bool,
    temp: &str,
) -> Option<&'static str> {
    // Normalize to a 'static temp so branches below never borrow the param.
    let home_t: &'static str = if temp == "c" { "c" } else { "f" };
    let to = match category {
        "length" if metric => match from {
            "mi" | "nmi" => "km",
            "yd" | "ft" => "m",
            "in" => "cm",
            "km" => "m",
            "m" => "km",
            "cm" => "m",
            _ => "m",
        },
        "length" => match from {
            "in" => "ft",
            "ft" => "mi",
            "yd" => "ft",
            "mi" => "km",
            "km" => "mi",
            "m" => "ft",
            "cm" => "in",
            _ => "ft",
        },
        "mass" if metric => match from {
            "lb" => "kg",
            "oz" => "g",
            "st" | "t" => "kg",
            "kg" => "g",
            "g" => "kg",
            "mg" | "ug" => "g",
            _ => "kg",
        },
        "mass" => match from {
            "oz" => "lb",
            "lb" => "oz",
            "st" => "lb",
            "g" => "oz",
            "kg" => "lb",
            _ => "oz",
        },
        "volume" if metric => match from {
            "gal" | "qt" => "l",
            "cup" | "pt" | "tbsp" | "tsp" | "floz" => "ml",
            "l" => "ml",
            "ml" => "l",
            _ => "ml",
        },
        "volume" => match from {
            "ml" => "cup",
            "l" => "gal",
            "cup" | "pt" => "floz",
            "gal" => "qt",
            "qt" => "cup",
            "tbsp" => "floz",
            "tsp" => "tbsp",
            _ => "cup",
        },
        "temperature" => {
            if from == home_t {
                if home_t == "c" {
                    "f"
                } else {
                    "c"
                }
            } else {
                home_t
            }
        }
        "speed" if metric => match from {
            "mph" | "kn" => "km/h",
            "ft/s" => "m/s",
            "m/s" => "km/h",
            _ => "m/s",
        },
        "speed" => match from {
            "mph" => "ft/s",
            "ft/s" | "kn" | "m/s" | "km/h" => "mph",
            _ => "mph",
        },
        "time" => match from {
            "s" => "min",
            "min" => "h",
            "h" => "d",
            "d" => "wk",
            _ => "h",
        },
        "data" => match from {
            "b" => "B",
            "B" => "KB",
            "Kb" => "KB",
            "KB" => "MB",
            "Mb" => "MB",
            "MB" => "GB",
            "Gb" => "GB",
            "GB" => "TB",
            "Tb" => "TB",
            "TB" => "PB",
            "Kib" => "KiB",
            "KiB" => "MiB",
            "Mib" => "MiB",
            "MiB" => "GiB",
            "Gib" => "GiB",
            "GiB" => "TiB",
            _ => "MB",
        },
        "data_rate" => match from {
            "bps" => "B/s",
            "Kbps" => "KB/s",
            "Mbps" => "MB/s",
            "Gbps" => "GB/s",
            "Tbps" => "TB/s",
            "B/s" => "bps",
            "KB/s" => "Kbps",
            "MB/s" => "Mbps",
            "GB/s" => "Gbps",
            "TB/s" => "Tbps",
            "KiB/s" => "MiB/s",
            "MiB/s" => "MB/s",
            "GiB/s" => "GB/s",
            _ => "MB/s",
        },
        "area" if metric => {
            if from == "ha" {
                "m2"
            } else {
                "ha"
            }
        }
        "area" => {
            if from == "acre" {
                "ft2"
            } else {
                "acre"
            }
        }
        "pressure" => {
            if from == "kpa" {
                "pa"
            } else {
                "kpa"
            }
        }
        "energy" => {
            if from == "kj" {
                "j"
            } else {
                "kj"
            }
        }
        "power" => {
            if from == "kw" {
                "w"
            } else {
                "kw"
            }
        }
        "angle" => {
            if from == "deg" {
                "rad"
            } else {
                "deg"
            }
        }
        "frequency" => {
            if from == "mhz" {
                "khz"
            } else {
                "mhz"
            }
        }
        _ => return None,
    };
    Some(to)
}

/// Split a regex amount group and its unit, undoing greedy magnitude lexes:
/// `36 kmph` lexes as number `36 k` + unit `mph`, but `kmph` is a real unit —
/// the unit reading wins. Otherwise applies the magnitude (`10k kg` → 10000).
pub(crate) fn split_amount_unit(raw_num: &str, unit_raw: &str) -> Option<(f64, String)> {
    let (num, _, word) = super::util::split_magnitude_word(raw_num);
    if let Some(w) = word {
        // Preserve original case of the greedy magnitude suffix (`8 K` + `ib`
        // must recombine as `Kib`, not `kib` → `KiB`).
        let trimmed = raw_num.trim_end();
        let orig_w = trimmed
            .len()
            .checked_sub(w.len())
            .and_then(|i| trimmed.get(i..))
            .unwrap_or(w);
        let combined = format!("{orig_w}{unit_raw}");
        if let Some(canon) = resolve_unit(&combined) {
            let v = super::util::parse_qty_number(num)?;
            return Some((v, canon));
        }
    }
    let v = super::util::parse_amount(raw_num)?;
    Some((v, resolve_unit(unit_raw)?))
}

pub(crate) fn unit_result(value: f64, from: &str, to: &str) -> Option<SearchResult> {
    let (result, label) = convert(value, from, to)?;
    let badge = if label == "data" {
        if is_bit_unit(from) || is_bit_unit(to) {
            "data · bits/bytes"
        } else {
            "data"
        }
    } else if label == "data_rate" {
        "data rate"
    } else {
        label
    };
    let formatted = format_number(result);
    let title = format!("{formatted} {to}");
    Some(SearchResult {
        id: format!("conv:{value}:{from}:{to}"),
        title: title.clone(),
        subtitle: format!("{value} {from} → {to} · {badge}"),
        kind: ResultKind::Conversion,
        score: 10_000,
        icon: Some("accessories-calculator".into()),
        action: Action::Copy(title.clone()),
        conversion: Some(ConversionView {
            left_title: format!("{value} {from}"),
            left_badge: badge.to_string(),
            right_title: title,
            right_badge: to.to_string(),
        }),
        matched: None,
    })
}

/// True when a canonical data or data-rate unit measures bits (not bytes).
pub(crate) fn is_bit_unit(canon: &str) -> bool {
    matches!(
        canon,
        "b" | "Kb"
            | "Mb"
            | "Gb"
            | "Tb"
            | "Pb"
            | "Kib"
            | "Mib"
            | "Gib"
            | "Tib"
            | "bps"
            | "Kbps"
            | "Mbps"
            | "Gbps"
            | "Tbps"
    )
}

/// Exact unit resolve (aliases → canonical).
pub(crate) fn resolve_unit(raw: &str) -> Option<String> {
    let n = normalize_unit(raw);
    // normalize_unit returns the input lowercased if unknown — verify via to_base / temp
    if matches!(n.as_str(), "c" | "f" | "k") {
        return Some(n);
    }
    if to_base(&n).is_some() {
        return Some(n);
    }
    None
}

/// Prefix / fuzzy unit prediction within a category.
pub(crate) fn predict_units(prefix: &str, category: &str, from: &str) -> Vec<String> {
    let p = prefix.trim();
    let mut hits: Vec<(i32, String)> = Vec::with_capacity(16);

    for (alias, canon) in UNIT_ALIASES {
        let cat = match to_base(canon) {
            Some((_, c)) => c,
            None if matches!(*canon, "c" | "f" | "k") => "temperature",
            None => continue,
        };
        if cat != category {
            continue;
        }
        if *canon == from {
            continue;
        }
        let score = if p.is_empty() {
            // Empty target: suggest common defaults
            50
        } else if *alias == p || *canon == p {
            1100
        } else if alias.eq_ignore_ascii_case(p) || canon.eq_ignore_ascii_case(p) {
            1000
        } else if alias.starts_with(p) {
            600 - alias.len() as i32
        } else if canon.starts_with(p) {
            550 - canon.len() as i32
        } else if alias.len() >= p.len()
            && alias
                .get(..p.len())
                .is_some_and(|s| s.eq_ignore_ascii_case(p))
        {
            500 - alias.len() as i32
        } else if canon.len() >= p.len()
            && canon
                .get(..p.len())
                .is_some_and(|s| s.eq_ignore_ascii_case(p))
        {
            400 - canon.len() as i32
        } else if p.len() >= 2 && super::util::contains_ignore_ascii_case(alias, p) {
            200 - alias.len() as i32
        } else {
            continue;
        };
        hits.push((score, (*canon).to_string()));
    }

    hits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut seen = std::collections::HashSet::with_capacity(hits.len());
    let mut out = Vec::with_capacity(hits.len());
    for (_, u) in hits {
        if !seen.contains(&u) {
            seen.insert(u.clone());
            out.push(u);
        }
    }

    // Empty prefix: prefer common targets per category. The first entries
    // follow the home region (metric vs US customary) so bare `10miles`
    // offers km in India and `10km` offers mi in the US.
    if p.is_empty() {
        let metric = super::home::home_uses_metric();
        let temp_home = super::home::home_temp_unit();
        let preferred: &[&str] = match category {
            "mass" if metric => &["kg", "g", "lb", "oz", "t"],
            "mass" => &["lb", "g", "oz", "t"],
            "length" if metric => &["km", "m", "cm", "mi", "ft", "in"],
            "length" => &["mi", "ft", "km", "cm", "in"],
            "volume" if metric => &["l", "ml", "cup", "gal"],
            "volume" => &["gal", "ml", "cup"],
            "temperature" if temp_home == "c" => &["c", "f", "k"],
            "temperature" => &["f", "c", "k"],
            "speed" if metric => &["km/h", "m/s", "mph", "kn"],
            "speed" => &["mph", "km/h", "kn"],
            "data" => match from {
                "Mb" | "Gb" | "Kb" | "Tb" | "Pb" | "b" => &["MB", "GB", "KB", "MiB", "B"],
                _ => &["MB", "GB", "Mb", "MiB", "GiB", "KB", "KiB"],
            },
            "data_rate" => match from {
                "Mbps" | "Gbps" | "Kbps" | "Tbps" | "bps" => &["MB/s", "GB/s", "KB/s", "MiB/s"],
                _ => &["Mbps", "Gbps", "Kbps", "MB/s", "MiB/s"],
            },
            "time" => &["min", "h", "d", "s", "wk"],
            "area" => &["ft2", "acre", "ha", "m2"],
            "pressure" => &["kpa", "pa", "bar", "psi"],
            "energy" => &["kj", "j", "kcal", "wh", "kwh"],
            "power" => &["kw", "w", "mw", "hp"],
            "angle" => &["deg", "rad"],
            "frequency" => &["mhz", "khz", "ghz", "hz"],
            _ => &[],
        };
        let mut ranked = Vec::new();
        for pref in preferred {
            if *pref != from && out.iter().any(|x| x == pref) {
                ranked.push((*pref).to_string());
            }
        }
        for u in out {
            if !ranked.contains(&u) {
                ranked.push(u);
            }
        }
        return ranked;
    }
    out
}

pub(crate) static UNIT_ALIASES: &[(&str, &str)] = &[
    // mass
    ("kg", "kg"),
    ("kilogram", "kg"),
    ("kilograms", "kg"),
    ("kgs", "kg"),
    ("g", "g"),
    ("gram", "g"),
    ("grams", "g"),
    ("mg", "mg"),
    ("milligram", "mg"),
    ("milligrams", "mg"),
    ("ug", "ug"),
    ("microgram", "ug"),
    ("micrograms", "ug"),
    ("lb", "lb"),
    ("lbs", "lb"),
    ("pound", "lb"),
    ("pounds", "lb"),
    ("oz", "oz"),
    ("ounce", "oz"),
    ("ounces", "oz"),
    ("t", "t"),
    ("tonne", "t"),
    ("tonnes", "t"),
    ("st", "st"),
    ("stone", "st"),
    ("stones", "st"),
    // length
    ("m", "m"),
    ("meter", "m"),
    ("meters", "m"),
    ("metre", "m"),
    ("metres", "m"),
    ("km", "km"),
    ("kilometer", "km"),
    ("kilometers", "km"),
    ("kilometre", "km"),
    ("kilometres", "km"),
    ("kms", "km"),
    ("cm", "cm"),
    ("centimeter", "cm"),
    ("centimeters", "cm"),
    ("mm", "mm"),
    ("millimeter", "mm"),
    ("millimeters", "mm"),
    ("um", "um"),
    ("nm", "nm"),
    ("mi", "mi"),
    ("mile", "mi"),
    ("miles", "mi"),
    ("ft", "ft"),
    ("foot", "ft"),
    ("feet", "ft"),
    ("in", "in"),
    ("inch", "in"),
    ("inches", "in"),
    ("yd", "yd"),
    ("yard", "yd"),
    ("yards", "yd"),
    ("nmi", "nmi"),
    // volume
    ("l", "l"),
    ("liter", "l"),
    ("liters", "l"),
    ("litre", "l"),
    ("litres", "l"),
    ("ml", "ml"),
    ("milliliter", "ml"),
    ("milliliters", "ml"),
    ("gal", "gal"),
    ("gallon", "gal"),
    ("gallons", "gal"),
    ("cup", "cup"),
    ("cups", "cup"),
    ("pt", "pt"),
    ("pint", "pt"),
    ("pints", "pt"),
    ("qt", "qt"),
    ("quart", "qt"),
    // temp
    ("c", "c"),
    ("celsius", "c"),
    ("centigrade", "c"),
    ("f", "f"),
    ("fahrenheit", "f"),
    ("k", "k"),
    ("kelvin", "k"),
    // speed
    ("mph", "mph"),
    ("km/h", "km/h"),
    ("kph", "km/h"),
    ("kmh", "km/h"),
    ("kmph", "km/h"),
    ("km/s", "km/s"),
    ("kmps", "km/s"),
    ("m/s", "m/s"),
    ("fps", "ft/s"),
    ("ft/s", "ft/s"),
    ("kn", "kn"),
    ("knot", "kn"),
    ("knots", "kn"),
    // time
    ("s", "s"),
    ("sec", "s"),
    ("second", "s"),
    ("seconds", "s"),
    ("ms", "ms"),
    ("us", "us"),
    ("min", "min"),
    ("minute", "min"),
    ("minutes", "min"),
    ("h", "h"),
    ("hr", "h"),
    ("hour", "h"),
    ("hours", "h"),
    ("d", "d"),
    ("day", "d"),
    ("days", "d"),
    ("wk", "wk"),
    ("week", "wk"),
    ("weeks", "wk"),
    ("mo", "mo"),
    ("month", "mo"),
    ("months", "mo"),
    ("yr", "yr"),
    ("year", "yr"),
    ("years", "yr"),
    // data (case-sensitive: b/kb/mb/gb = bits, B/KB/MB/GB = bytes)
    ("b", "b"),
    ("bit", "b"),
    ("bits", "b"),
    ("B", "B"),
    ("byte", "B"),
    ("bytes", "B"),
    ("kb", "Kb"),
    ("Kb", "Kb"),
    ("kbit", "Kb"),
    ("kbits", "Kb"),
    ("Kbit", "Kb"),
    ("Kbits", "Kb"),
    ("KB", "KB"),
    ("kB", "KB"),
    ("mb", "Mb"),
    ("Mb", "Mb"),
    ("mbit", "Mb"),
    ("mbits", "Mb"),
    ("Mbit", "Mb"),
    ("Mbits", "Mb"),
    ("MB", "MB"),
    ("gb", "Gb"),
    ("Gb", "Gb"),
    ("gbit", "Gb"),
    ("gbits", "Gb"),
    ("Gbit", "Gb"),
    ("Gbits", "Gb"),
    ("GB", "GB"),
    ("tb", "Tb"),
    ("Tb", "Tb"),
    ("tbit", "Tb"),
    ("tbits", "Tb"),
    ("Tbit", "Tb"),
    ("Tbits", "Tb"),
    ("TB", "TB"),
    ("pb", "Pb"),
    ("Pb", "Pb"),
    ("pbit", "Pb"),
    ("pbits", "Pb"),
    ("Pbit", "Pb"),
    ("Pbits", "Pb"),
    ("PB", "PB"),
    ("Kib", "Kib"),
    ("kibit", "Kib"),
    ("kibits", "Kib"),
    ("KiB", "KiB"),
    ("Mib", "Mib"),
    ("mibit", "Mib"),
    ("mibits", "Mib"),
    ("MiB", "MiB"),
    ("Gib", "Gib"),
    ("gibit", "Gib"),
    ("gibits", "Gib"),
    ("GiB", "GiB"),
    ("Tib", "Tib"),
    ("tibit", "Tib"),
    ("tibits", "Tib"),
    ("TiB", "TiB"),
    ("PiB", "PiB"),
    // data rates (case-sensitive: Mbps = megabits/s, MB/s = megabytes/s)
    ("bps", "bps"),
    ("b/s", "bps"),
    ("bit/s", "bps"),
    ("kbps", "Kbps"),
    ("Kbps", "Kbps"),
    ("kb/s", "Kbps"),
    ("Kb/s", "Kbps"),
    ("kbit/s", "Kbps"),
    ("mbps", "Mbps"),
    ("Mbps", "Mbps"),
    ("mb/s", "Mbps"),
    ("Mb/s", "Mbps"),
    ("mbit/s", "Mbps"),
    ("gbps", "Gbps"),
    ("Gbps", "Gbps"),
    ("gb/s", "Gbps"),
    ("Gb/s", "Gbps"),
    ("gbit/s", "Gbps"),
    ("tbps", "Tbps"),
    ("Tbps", "Tbps"),
    ("tb/s", "Tbps"),
    ("Tb/s", "Tbps"),
    ("tbit/s", "Tbps"),
    ("B/s", "B/s"),
    ("Bps", "B/s"),
    ("KB/s", "KB/s"),
    ("kB/s", "KB/s"),
    ("KBps", "KB/s"),
    ("MB/s", "MB/s"),
    ("MBps", "MB/s"),
    ("GB/s", "GB/s"),
    ("GBps", "GB/s"),
    ("TB/s", "TB/s"),
    ("TBps", "TB/s"),
    ("KiB/s", "KiB/s"),
    ("MiB/s", "MiB/s"),
    ("GiB/s", "GiB/s"),
    // area
    ("m2", "m2"),
    ("km2", "km2"),
    ("cm2", "cm2"),
    ("ft2", "ft2"),
    ("in2", "in2"),
    ("mi2", "mi2"),
    ("sqft", "ft2"),
    ("acre", "acre"),
    ("acres", "acre"),
    ("ha", "ha"),
    ("hectare", "ha"),
    // volume (extra canonicals for prediction)
    ("m3", "m3"),
    ("cm3", "cm3"),
    ("tbsp", "tbsp"),
    ("tsp", "tsp"),
    ("floz", "floz"),
    ("ukgal", "ukgal"),
    // pressure
    ("pa", "pa"),
    ("pascal", "pa"),
    ("pascals", "pa"),
    ("kpa", "kpa"),
    ("kilopascal", "kpa"),
    ("kilopascals", "kpa"),
    ("bar", "bar"),
    ("atm", "atm"),
    ("atmosphere", "atm"),
    ("atmospheres", "atm"),
    ("psi", "psi"),
    ("mmhg", "mmhg"),
    // energy
    ("j", "j"),
    ("joule", "j"),
    ("joules", "j"),
    ("kj", "kj"),
    ("kilojoule", "kj"),
    ("kilojoules", "kj"),
    ("cal", "cal"),
    ("calorie", "cal"),
    ("calories", "cal"),
    ("kcal", "kcal"),
    ("kilocalorie", "kcal"),
    ("kilocalories", "kcal"),
    ("wh", "wh"),
    ("watthour", "wh"),
    ("watthours", "wh"),
    ("kwh", "kwh"),
    ("kilowatthour", "kwh"),
    ("kilowatthours", "kwh"),
    ("btu", "btu"),
    ("btus", "btu"),
    ("ev", "ev"),
    ("electronvolt", "ev"),
    ("electronvolts", "ev"),
    // power
    ("w", "w"),
    ("watt", "w"),
    ("watts", "w"),
    ("kw", "kw"),
    ("kilowatt", "kw"),
    ("kilowatts", "kw"),
    ("mw", "mw"),
    ("megawatt", "mw"),
    ("megawatts", "mw"),
    ("hp", "hp"),
    ("horsepower", "hp"),
    // angle
    ("deg", "deg"),
    ("degree", "deg"),
    ("degrees", "deg"),
    ("rad", "rad"),
    ("radian", "rad"),
    ("radians", "rad"),
    // frequency
    ("hz", "hz"),
    ("hertz", "hz"),
    ("khz", "khz"),
    ("kilohertz", "khz"),
    ("mhz", "mhz"),
    ("megahertz", "mhz"),
    ("ghz", "ghz"),
    ("gigahertz", "ghz"),
];

/// Exact case-sensitive lookup for data and data-rate units so bit/byte
/// symbols (`mb` vs `MB`, `b` vs `B`, `Mbps` vs `MB/s`) are never collapsed
/// by lowercase folding.
fn resolve_data_unit_case_sensitive(u: &str) -> Option<&'static str> {
    match u {
        // Decimal bytes
        "B" => Some("B"),
        "KB" | "kB" => Some("KB"),
        "MB" => Some("MB"),
        "GB" => Some("GB"),
        "TB" => Some("TB"),
        "PB" => Some("PB"),
        // Decimal bits (note: `mB` is historically ambiguous/typo for MB or Mb?
        // In strict SI only lowercase `b` = bit, uppercase `B` = byte.)
        "b" => Some("b"),
        "kb" | "Kb" | "kbit" | "kbits" | "Kbit" | "Kbits" => Some("Kb"),
        "mb" | "Mb" | "mbit" | "mbits" | "Mbit" | "Mbits" => Some("Mb"),
        "gb" | "Gb" | "gbit" | "gbits" | "Gbit" | "Gbits" => Some("Gb"),
        "tb" | "Tb" | "tbit" | "tbits" | "Tbit" | "Tbits" => Some("Tb"),
        "pb" | "Pb" | "pbit" | "pbits" | "Pbit" | "Pbits" => Some("Pb"),
        // Binary bytes (IEC)
        "KiB" | "kib" => Some("KiB"),
        "MiB" | "mib" => Some("MiB"),
        "GiB" | "gib" => Some("GiB"),
        "TiB" | "tib" => Some("TiB"),
        "PiB" | "pib" => Some("PiB"),
        // Binary bits (IEC)
        "Kib" | "kibit" | "kibits" | "Kibit" | "Kibits" => Some("Kib"),
        "Mib" | "mibit" | "mibits" | "Mibit" | "Mibits" => Some("Mib"),
        "Gib" | "gibit" | "gibits" | "Gibit" | "Gibits" => Some("Gib"),
        "Tib" | "tibit" | "tibits" | "Tibit" | "Tibits" => Some("Tib"),
        // Data rates (bits/s)
        "bps" | "b/s" | "bit/s" | "bits/s" => Some("bps"),
        "kbps" | "Kbps" | "kb/s" | "Kb/s" | "kbit/s" => Some("Kbps"),
        "mbps" | "Mbps" | "mb/s" | "Mb/s" | "mbit/s" => Some("Mbps"),
        "gbps" | "Gbps" | "gb/s" | "Gb/s" | "gbit/s" => Some("Gbps"),
        "tbps" | "Tbps" | "tb/s" | "Tb/s" | "tbit/s" => Some("Tbps"),
        // Data rates (bytes/s)
        "B/s" | "Bps" | "byte/s" | "bytes/s" => Some("B/s"),
        "KB/s" | "kB/s" | "KBps" | "kBps" => Some("KB/s"),
        "MB/s" | "MBps" => Some("MB/s"),
        "GB/s" | "GBps" => Some("GB/s"),
        "TB/s" | "TBps" => Some("TB/s"),
        "KiB/s" | "kib/s" | "KiBps" => Some("KiB/s"),
        "MiB/s" | "mib/s" | "MiBps" => Some("MiB/s"),
        "GiB/s" | "gib/s" | "GiBps" => Some("GiB/s"),
        _ => None,
    }
}

pub(crate) fn normalize_unit(u: &str) -> String {
    // Case-sensitive data & data-rate resolution FIRST so `mb` (megabit) and
    // `MB` (megabyte), `b` (bit) and `B` (byte), `Mbps` and `MB/s` never fold
    // together.
    let trimmed = u.trim();
    if let Some(canon) = resolve_data_unit_case_sensitive(trimmed) {
        return canon.to_string();
    }

    // Single-pass lowercase + symbol fold (was 6 chained `replace` allocs).
    let mut s = String::with_capacity(u.len());
    for c in u.chars() {
        match c {
            '°' | '^' => {}
            'µ' | 'μ' => s.push('u'),
            '²' => s.push('2'),
            '³' => s.push('3'),
            _ => {
                if c.is_ascii() {
                    s.push(c.to_ascii_lowercase());
                } else {
                    s.extend(c.to_lowercase());
                }
            }
        }
    }
    let u = s;

    // Prefer alias table for consistency with prediction
    for (alias, canon) in UNIT_ALIASES {
        if *alias == u {
            return (*canon).to_string();
        }
    }

    match u.as_str() {
        "micrometre" | "micrometers" | "micrometres" | "micron" | "microns" => "um".into(),
        "nanometre" | "nanometers" | "nanometres" => "nm".into(),
        "nauticalmile" | "nauticalmiles" => "nmi".into(),
        "micrograms" | "microgram" => "ug".into(),
        "metric ton" | "metric tons" => "t".into(),
        "cubicmeters" | "cubicmetre" | "cubicmeter" => "m3".into(),
        "cubiccentimeters" | "cc" => "cm3".into(),
        "usgal" => "gal".into(),
        "ukgallons" | "ukgallon" | "impgal" => "ukgal".into(),
        "tablespoons" | "tablespoon" | "tbsp" => "tbsp".into(),
        "teaspoons" | "teaspoon" | "tsp" => "tsp".into(),
        "fluidounces" | "fluidounce" | "floz" => "floz".into(),
        "milliseconds" | "millisecond" | "millis" | "msec" => "ms".into(),
        "microseconds" | "microsecond" | "usecs" => "us".into(),
        "weeks" | "week" => "wk".into(),
        "months" | "month" => "mo".into(),
        "years" | "year" | "yrs" | "yr" => "yr".into(),
        "petabytes" | "petabyte" | "pbytes" | "pbyte" => "PB".into(),
        "terabytes" | "terabyte" | "tbytes" | "tbyte" => "TB".into(),
        "gigabytes" | "gigabyte" | "gbytes" | "gbyte" => "GB".into(),
        "megabytes" | "megabyte" | "mbytes" | "mbyte" => "MB".into(),
        "kilobytes" | "kilobyte" | "kbytes" | "kbyte" => "KB".into(),
        "petabits" | "petabit" | "pbits" | "pbit" => "Pb".into(),
        "terabits" | "terabit" | "tbits" | "tbit" => "Tb".into(),
        "gigabits" | "gigabit" | "gbits" | "gbit" => "Gb".into(),
        "megabits" | "megabit" | "mbits" | "mbit" => "Mb".into(),
        "kilobits" | "kilobit" | "kbits" | "kbit" => "Kb".into(),
        "pebibytes" | "pebibyte" | "pib" => "PiB".into(),
        "tebibytes" | "tebibyte" | "tib" => "TiB".into(),
        "gibibytes" | "gibibyte" | "gib" => "GiB".into(),
        "mebibytes" | "mebibyte" | "mib" => "MiB".into(),
        "kibibytes" | "kibibyte" | "kib" => "KiB".into(),
        "kibibits" | "kibibit" | "kibits" | "kibit" => "Kib".into(),
        "mebibits" | "mebibit" | "mibits" | "mibit" => "Mib".into(),
        "gibibits" | "gibibit" | "gibits" | "gibit" => "Gib".into(),
        "tebibits" | "tebibit" | "tibits" | "tibit" => "Tib".into(),
        "bytes" | "byte" => "B".into(),
        "bits" | "bit" => "b".into(),
        "mps" | "meterspersecond" | "metrespersecond" => "m/s".into(),
        "kilometersperhour" | "kilometresperhour" => "km/h".into(),
        "kilometerspersecond" | "kilometrespersecond" => "km/s".into(),
        "mi/h" | "milesperhour" => "mph".into(),
        "fps" | "ft/s" | "feetpersecond" => "ft/s".into(),
        "kt" | "kts" => "kn".into(),
        "sqm" | "squaremeters" | "squaremetres" => "m2".into(),
        "sqkm" | "squarekilometers" => "km2".into(),
        "sqcm" => "cm2".into(),
        "squarefeet" | "squarefoot" => "ft2".into(),
        "sqin" | "squareinches" => "in2".into(),
        "sqmi" | "squaremiles" => "mi2".into(),
        "pascals" | "pascal" => "pa".into(),
        "kilopascals" | "kilopascal" => "kpa".into(),
        "bars" => "bar".into(),
        "atmospheres" | "atmosphere" | "ats" => "atm".into(),
        "poundspersquareinch" => "psi".into(),
        "torr" => "mmhg".into(),
        "joules" | "joule" => "j".into(),
        "kilojoules" | "kilojoule" => "kj".into(),
        "calories" | "calorie" => "cal".into(),
        "kilocalories" | "kilocalorie" | "caloriesfood" => "kcal".into(),
        "watthours" | "watthour" => "wh".into(),
        "kilowatthours" | "kilowatthour" => "kwh".into(),
        "electronvolts" | "electronvolt" => "ev".into(),
        "btus" => "btu".into(),
        "watts" | "watt" => "w".into(),
        "kilowatts" | "kilowatt" => "kw".into(),
        "megawatts" | "megawatt" => "mw".into(),
        "horsepower" => "hp".into(),
        "degrees" | "degree" => "deg".into(),
        "radians" | "radian" => "rad".into(),
        "hertz" => "hz".into(),
        "kilohertz" => "khz".into(),
        "megahertz" => "mhz".into(),
        "gigahertz" => "ghz".into(),
        "\"" => "in".into(),
        other => other.to_string(),
    }
}

pub(crate) fn convert(value: f64, from: &str, to: &str) -> Option<(f64, &'static str)> {
    if !value.is_finite() {
        return None;
    }
    if matches!(from, "c" | "f" | "k") && matches!(to, "c" | "f" | "k") {
        let c = match from {
            "c" => value,
            "f" => (value - 32.0) * 5.0 / 9.0,
            "k" => value - 273.15,
            _ => return None,
        };
        let out = match to {
            "c" => c,
            "f" => c * 9.0 / 5.0 + 32.0,
            "k" => c + 273.15,
            _ => return None,
        };
        return Some((out, "temperature"));
    }

    let (from_base, cat) = to_base(from)?;
    let (to_base, cat2) = to_base(to)?;
    if cat != cat2 {
        return None;
    }
    let out = value * from_base / to_base;
    out.is_finite().then_some((out, cat))
}

pub(crate) fn to_base(unit: &str) -> Option<(f64, &'static str)> {
    match unit {
        // length → m
        "m" => Some((1.0, "length")),
        "km" => Some((1000.0, "length")),
        "cm" => Some((0.01, "length")),
        "mm" => Some((0.001, "length")),
        "um" => Some((1e-6, "length")),
        "nm" => Some((1e-9, "length")),
        "mi" => Some((1609.344, "length")),
        "yd" => Some((0.9144, "length")),
        "ft" => Some((0.3048, "length")),
        "in" => Some((0.0254, "length")),
        "nmi" => Some((1852.0, "length")),
        // mass → g
        "g" => Some((1.0, "mass")),
        "kg" => Some((1000.0, "mass")),
        "mg" => Some((0.001, "mass")),
        "ug" => Some((1e-6, "mass")),
        "t" => Some((1_000_000.0, "mass")),
        "lb" => Some((453.59237, "mass")),
        "oz" => Some((28.349523125, "mass")),
        "st" => Some((6350.29318, "mass")),
        // volume → L
        "l" => Some((1.0, "volume")),
        "ml" => Some((0.001, "volume")),
        "m3" => Some((1000.0, "volume")),
        "cm3" => Some((0.001, "volume")),
        "gal" => Some((3.785411784, "volume")),
        "ukgal" => Some((4.54609, "volume")),
        "qt" => Some((0.946352946, "volume")),
        "pt" => Some((0.473176473, "volume")),
        "cup" => Some((0.2365882365, "volume")),
        "tbsp" => Some((0.0147867648, "volume")),
        "tsp" => Some((0.00492892159, "volume")),
        "floz" => Some((0.0295735296, "volume")),
        // time → s
        "s" => Some((1.0, "time")),
        "ms" => Some((0.001, "time")),
        "us" => Some((1e-6, "time")),
        "min" => Some((60.0, "time")),
        "h" => Some((3600.0, "time")),
        "d" => Some((86400.0, "time")),
        "wk" => Some((604800.0, "time")),
        "mo" => Some((2_629_746.0, "time")),
        "yr" => Some((31_556_952.0, "time")),
        // data → bytes (1 byte = 8 bits; decimal SI for KB/MB/GB, binary IEC for KiB/MiB/GiB)
        "B" => Some((1.0, "data")),
        "KB" => Some((1000.0, "data")),
        "MB" => Some((1_000_000.0, "data")),
        "GB" => Some((1_000_000_000.0, "data")),
        "TB" => Some((1e12, "data")),
        "PB" => Some((1e15, "data")),
        "KiB" => Some((1024.0, "data")),
        "MiB" => Some((1024.0_f64.powi(2), "data")),
        "GiB" => Some((1024.0_f64.powi(3), "data")),
        "TiB" => Some((1024.0_f64.powi(4), "data")),
        "PiB" => Some((1024.0_f64.powi(5), "data")),
        // data (bits → bytes: divide by 8)
        "b" => Some((0.125, "data")),
        "Kb" => Some((125.0, "data")),
        "Mb" => Some((125_000.0, "data")),
        "Gb" => Some((125_000_000.0, "data")),
        "Tb" => Some((1.25e11, "data")),
        "Pb" => Some((1.25e14, "data")),
        "Kib" => Some((1024.0 / 8.0, "data")),
        "Mib" => Some((1024.0_f64.powi(2) / 8.0, "data")),
        "Gib" => Some((1024.0_f64.powi(3) / 8.0, "data")),
        "Tib" => Some((1024.0_f64.powi(4) / 8.0, "data")),
        // data rate → bytes/s
        "bps" => Some((0.125, "data_rate")),
        "Kbps" => Some((125.0, "data_rate")),
        "Mbps" => Some((125_000.0, "data_rate")),
        "Gbps" => Some((125_000_000.0, "data_rate")),
        "Tbps" => Some((1.25e11, "data_rate")),
        "B/s" => Some((1.0, "data_rate")),
        "KB/s" => Some((1000.0, "data_rate")),
        "MB/s" => Some((1_000_000.0, "data_rate")),
        "GB/s" => Some((1_000_000_000.0, "data_rate")),
        "TB/s" => Some((1e12, "data_rate")),
        "KiB/s" => Some((1024.0, "data_rate")),
        "MiB/s" => Some((1024.0_f64.powi(2), "data_rate")),
        "GiB/s" => Some((1024.0_f64.powi(3), "data_rate")),
        // speed → m/s
        "m/s" => Some((1.0, "speed")),
        "km/h" => Some((1000.0 / 3600.0, "speed")),
        "km/s" => Some((1000.0, "speed")),
        "mph" => Some((1609.344 / 3600.0, "speed")),
        "ft/s" => Some((0.3048, "speed")),
        "kn" => Some((1852.0 / 3600.0, "speed")),
        // area → m²
        "m2" => Some((1.0, "area")),
        "km2" => Some((1_000_000.0, "area")),
        "cm2" => Some((0.0001, "area")),
        "mm2" => Some((1e-6, "area")),
        "ft2" => Some((0.09290304, "area")),
        "in2" => Some((0.00064516, "area")),
        "acre" => Some((4046.8564224, "area")),
        "ha" => Some((10000.0, "area")),
        "mi2" => Some((2_589_988.110336, "area")),
        // pressure → Pa
        "pa" => Some((1.0, "pressure")),
        "kpa" => Some((1000.0, "pressure")),
        "bar" => Some((100_000.0, "pressure")),
        "atm" => Some((101_325.0, "pressure")),
        "psi" => Some((6894.757293168, "pressure")),
        "mmhg" => Some((133.322387415, "pressure")),
        // energy → J
        "j" => Some((1.0, "energy")),
        "kj" => Some((1000.0, "energy")),
        "cal" => Some((4.184, "energy")),
        "kcal" => Some((4184.0, "energy")),
        "wh" => Some((3600.0, "energy")),
        "kwh" => Some((3_600_000.0, "energy")),
        "ev" => Some((1.602176634e-19, "energy")),
        "btu" => Some((1055.05585262, "energy")),
        // power → W
        "w" => Some((1.0, "power")),
        "kw" => Some((1000.0, "power")),
        "mw" => Some((1_000_000.0, "power")),
        "hp" => Some((745.699871582, "power")),
        // angle → rad
        "rad" => Some((1.0, "angle")),
        "deg" => Some((std::f64::consts::PI / 180.0, "angle")),
        // frequency → Hz
        "hz" => Some((1.0, "frequency")),
        "khz" => Some((1000.0, "frequency")),
        "mhz" => Some((1_000_000.0, "frequency")),
        "ghz" => Some((1_000_000_000.0, "frequency")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{home_default_unit, try_conversion, try_conversion_predict, try_unit_home};

    #[test]
    fn mb_vs_upper_mb_distinguish_bits_from_bytes() {
        assert_eq!(
            try_conversion("100 mb to MB").expect("mb→MB").title,
            "12.5 MB"
        );
        assert_eq!(
            try_conversion("100 MB to mb").expect("MB→Mb").title,
            "800 Mb"
        );
        assert_eq!(
            try_conversion("1 GB to Mb").expect("GB→Mb").title,
            "8000 Mb"
        );
        assert_eq!(try_conversion("8 b to B").expect("b→B").title, "1 B");
        assert_eq!(try_conversion("1 B to b").expect("B→b").title, "8 b");
        assert_eq!(
            try_conversion("100 Mbps to MB/s").expect("Mbps→MB/s").title,
            "12.5 MB/s"
        );
        assert_eq!(
            try_conversion("10 MB/s to Mbps").expect("MB/s→Mbps").title,
            "80 Mbps"
        );
        assert_eq!(
            try_conversion("1 GB to MiB").expect("GB→MiB").title,
            "953.674 MiB"
        );
        assert_eq!(
            try_conversion("100 Mbit to MB").expect("Mbit→MB").title,
            "12.5 MB"
        );
        assert_eq!(
            try_conversion("100 megabytes to Mb")
                .expect("megabytes→Mb")
                .title,
            "800 Mb"
        );
        assert_eq!(
            try_conversion("8 Kib to KiB").expect("Kib→KiB").title,
            "1 KiB"
        );
    }

    #[test]
    fn speed_units_complete() {
        // km/s was missing; kmph/kmps abbreviations now resolve.
        let r = try_conversion("36 kmph to m/s").expect("kmph");
        assert_eq!(r.title, "10 m/s");
        let r = try_conversion("1 kmps to m/s").expect("kmps");
        assert_eq!(r.title, "1000 m/s");
        // Slash forms parse directly in the unit grammar now.
        let r = try_conversion("10 m/s to kph").expect("slash unit");
        assert_eq!(r.title, "36 km/h");
    }

    #[test]
    fn bare_temperature_converts_to_home_default() {
        // Region-independent: F→C and C→F round-trip in every region
        // (home temp only decides same-unit input: `30c`→F everywhere).
        let r = try_unit_home("100f").expect("bare f");
        assert!(r.title.starts_with("37.7778"), "{}", r.title);
        let r = try_unit_home("30c").expect("bare c");
        assert!(r.title.starts_with("86"), "{}", r.title);
        // Other bare lanes belong to unitmath — stay out.
        assert!(try_unit_home("10miles").is_none());
        assert!(try_unit_home("10kg").is_none());
        // Glued magnitudes belong to math, not bare units.
        assert!(try_unit_home("10k").is_none());
        assert!(try_unit_home("100").is_none());
        assert!(try_unit_home("firefox").is_none());
    }

    #[test]
    fn home_defaults_follow_region() {
        // India: metric, C.
        assert_eq!(home_default_unit("length", "mi", true, "c"), Some("km"));
        assert_eq!(home_default_unit("temperature", "f", true, "c"), Some("c"));
        assert_eq!(home_default_unit("speed", "mph", true, "c"), Some("km/h"));
        // US: customary, F.
        assert_eq!(home_default_unit("length", "km", false, "f"), Some("mi"));
        assert_eq!(home_default_unit("temperature", "c", false, "f"), Some("f"));
        assert_eq!(home_default_unit("speed", "km/h", false, "f"), Some("mph"));
    }

    #[test]
    fn magnitude_suffix_converts() {
        // Audit P3 (Pass 7): `10k kg` works like finance amounts.
        let r = try_conversion("10k kg to lb").expect("10k kg");
        assert!(r.title.starts_with("22046.2"), "{}", r.title);
        let r = try_conversion("1cr g to kg").expect("1cr");
        assert_eq!(r.title, "10000 kg");
        // Bare `k` stays kelvin (suffix must not steal the unit).
        assert!(try_conversion("10 k to c").is_some());
        assert!(try_conversion("10 kg to lb").is_some());
    }

    #[test]
    fn fractional_quantity_converts() {
        // `2/3 cup to ml` → 0.6667 × 236.588 ml = 157.725 ml.
        let r = try_conversion("2/3 cup to ml").expect("fraction");
        assert_eq!(r.title, "157.725 ml");
        let r = try_conversion("1/2 cup to ml").expect("fraction");
        assert_eq!(r.title, "118.294 ml");
    }

    #[test]
    fn predictions_are_ranked_rows_for_the_picker() {
        let preds = try_conversion_predict("10 kg to ").expect("predictions");
        assert!(preds.len() > 1, "need multiple predicted rows");
        // Every prediction carries a conversion view: row 0 becomes the fixed
        // hero card and the set as a whole is what the picker detects.
        for r in &preds {
            assert!(r.conversion.is_some(), "missing card view on {}", r.id);
        }
        assert!(
            preds[0].score > preds[1].score,
            "best prediction ranks first; scores must strictly decrease so the UI can derive rank"
        );
        // Exact conversions keep a single result.
        let exact = try_conversion("10 kg to lb").expect("exact");
        assert!(exact.conversion.is_some());
    }

    #[test]
    fn temperature_and_specialty_predictions() {
        // Audit Batch 08: `to_base` gap dropped all temperature predictions.
        let preds = try_conversion_predict("100 c to ").expect("temp predictions");
        assert!(preds.len() >= 2, "want f + k predictions");
        assert!(preds.iter().any(|r| r.title.ends_with(" f")));
        assert!(preds.iter().any(|r| r.title.ends_with(" k")));
        // Pressure/energy/power now have aliases so empty-target predicts.
        let preds = try_conversion_predict("10 pa to ").expect("pressure predictions");
        assert!(preds.iter().any(|r| r.title.ends_with(" kpa")));
        let preds = try_conversion_predict("10 j to ").expect("energy predictions");
        assert!(preds.iter().any(|r| r.title.ends_with(" kj")));
        // Prefix match is case-insensitive without allocating.
        let preds = try_conversion_predict("10 kg to PO").expect("case-insensitive prefix");
        assert!(preds.iter().any(|r| r.title.ends_with(" lb")));
        // Non-finite conversions never produce cards.
        assert!(super::convert(f64::INFINITY, "kg", "lb").is_none());
    }
}
