//! Unit arithmetic engine (T1): same-dimension add/sub, ×/÷ by a bare number,
//! `% of` / `tip % on` quantities, fractions (`1/2 cup`) and compound speed
//! (`5km / 2h`, `60km/h * 2`). Everything renders on the Raycast-style card.
//!
//! Routing rule: the duration provider still owns time arithmetic (`2h + 30m`,
//! `1h 30min * 2`); this engine covers every other dimension (length, mass,
//! data, volume, area, speed). Single-letter `m`/`b`/`t` are units here.

use super::units::{normalize_unit, to_base};
use super::util::{card_result, format_number, parse_qty_number};
use crate::providers::SearchResult;
use once_cell::sync::Lazy;
use regex::Regex;
use std::borrow::Cow;

#[derive(Clone)]
struct Qty {
    /// Value in base unit (m, g, b, l, m², m/s, s…).
    base: f64,
    /// Category from `units::to_base`; `None` = dimensionless.
    cat: Option<&'static str>,
    /// Original canonical unit for display (e.g. "cup", "km/h").
    unit: Option<String>,
    /// Precomputed display (speed from unit division).
    display: Option<String>,
}

pub(crate) fn try_unit_math(q: &str) -> Option<SearchResult> {
    if let Some(r) = try_pct_units(q) {
        return Some(r);
    }
    if let Some(r) = try_tip_units(q) {
        return Some(r);
    }

    let norm: Cow<str> = if q.contains(['×', '÷']) {
        Cow::Owned(q.replace('×', "*").replace('÷', "/"))
    } else {
        Cow::Borrowed(q)
    };
    let (qty, had_op, unitful, had_fraction) = parse_expr(&norm)?;
    if !unitful {
        // Pure-number expression → plain math owns it.
        return None;
    }
    // Bare unit values ("5km", "500g", "2kg") render the home-aware value;
    // a bare fraction quantity ("1/2 cup") shows in its original unit.
    if !had_op && !had_fraction {
        return bare_value_card(&qty, q.trim());
    }

    let formatted = if had_fraction {
        // Show a bare fraction in its original unit ("0.5 cup"). Compound
        // results (e.g. "1/2 cup + 1/2 cup") lose the unit in add_sub, so
        // fall back to the smart display instead of dropping the query.
        if let Some(u) = qty.unit.as_deref() {
            let f = unit_factor(u)?;
            if !qty.base.is_finite() {
                return None;
            }
            let v = qty.base / f;
            if !v.is_finite() {
                return None;
            }
            format!("{} {}", format_number(v), u)
        } else {
            if !qty.base.is_finite() {
                return None;
            }
            display_qty(&qty)
        }
    } else {
        if !qty.base.is_finite() {
            return None;
        }
        display_qty(&qty)
    };
    let shown = q.trim().to_string();
    Some(card_result(
        formatted.clone(),
        format!("= {shown}"),
        formatted.clone(),
        shown,
        "expression",
        formatted,
        "result",
    ))
}

/// Bare unit value ("5km", "500g", "2kg") → home-aware value on the card
/// (`10miles` reads as km in India, not base meters).
/// Single-letter `m`/`b`/`t` stay unresolved here: they are ambiguous
/// (meters vs minutes/million, bytes vs billion, tonne vs trillion).
fn bare_value_card(qty: &Qty, shown: &str) -> Option<SearchResult> {
    let unit = qty.unit.as_deref()?;
    if unit.eq_ignore_ascii_case("m")
        || unit.eq_ignore_ascii_case("b")
        || unit.eq_ignore_ascii_case("t")
    {
        return None;
    }
    if !qty.base.is_finite() {
        return None;
    }
    let factor = unit_factor(unit)?;
    let orig = qty.base / factor;
    if !orig.is_finite() {
        return None;
    }
    let base_unit = match qty.cat {
        Some("length") => "m",
        Some("mass") => "g",
        Some("volume") => "l",
        Some("data") => "b",
        Some("time") => "s",
        Some("area") => "m2",
        Some("speed") => "m/s",
        Some("pressure") => "pa",
        Some("energy") => "j",
        Some("power") => "w",
        Some("angle") => "rad",
        Some("frequency") => "hz",
        _ => return None,
    };
    // Home display unit for the convertible categories; time/data keep
    // their existing human rendering (durations, smart prefixes).
    let display_unit: &'static str = match qty.cat {
        Some("length") | Some("mass") | Some("volume") => {
            let prefs = super::home::home_prefs();
            let canon = normalize_unit(unit);
            super::units::home_default_unit(
                qty.cat.unwrap_or("length"),
                &canon,
                prefs.metric,
                prefs.temp,
            )
            .unwrap_or(base_unit)
        }
        _ => base_unit,
    };
    let title = match qty.cat {
        Some("time") => {
            if qty.base < 0.0 {
                format!("-{}", super::duration::format_duration(qty.base.abs()))
            } else {
                super::duration::format_duration(qty.base)
            }
        }
        Some("data") | Some("data_rate") | Some("area") | Some("speed") | Some("pressure")
        | Some("energy") | Some("power") | Some("angle") | Some("frequency") => {
            smart_prefix_for(qty.base, qty.cat.unwrap_or("data"), Some(unit))
        }
        _ => {
            let (df, _) = to_base(display_unit)?;
            let v = qty.base / df;
            if !v.is_finite() {
                return None;
            }
            format!("{} {display_unit}", format_number(v))
        }
    };
    let subtitle = format!("{} {} = {title}", format_number(orig), unit);
    Some(card_result(
        title.clone(),
        subtitle.clone(),
        subtitle,
        shown.to_string(),
        display_unit,
        title,
        "base",
    ))
}

/// `N% of QTY` → QTY × N/100 (unit-aware; pure-number targets stay in math).
fn try_pct_units(q: &str) -> Option<SearchResult> {
    static RE: Lazy<Regex> =
        Lazy::new(|| Regex::new(r"(?i)^\s*([+-]?\d+(?:\.\d+)?)\s*%\s*of\s*(.+?)\s*$").unwrap());
    let c = RE.captures(q)?;
    let pct: f64 = c.get(1)?.as_str().parse().ok()?;
    let (qty, _, unitful, _) = parse_expr(c.get(2)?.as_str())?;
    if !unitful {
        return None;
    }
    let mut out = qty.clone();
    out.base = qty.base * pct / 100.0;
    if !out.base.is_finite() {
        return None;
    }
    out.display = None;
    let formatted = display_qty(&out);
    let shown = c.get(2)?.as_str().trim();
    Some(card_result(
        formatted.clone(),
        format!("{pct}% of {shown}"),
        formatted.clone(),
        format!("{pct}% of {shown}"),
        "percentage",
        formatted,
        "result",
    ))
}

/// `tip N% on QTY` → total including tip (unit-aware).
fn try_tip_units(q: &str) -> Option<SearchResult> {
    static RE: Lazy<Regex> = Lazy::new(|| {
        Regex::new(r"(?i)^\s*tip\s+([+-]?\d+(?:\.\d+)?)\s*%\s*(?:on|for)\s*(.+?)\s*$").unwrap()
    });
    let c = RE.captures(q)?;
    let pct: f64 = c.get(1)?.as_str().parse().ok()?;
    let (qty, _, unitful, _) = parse_expr(c.get(2)?.as_str())?;
    if !unitful {
        return None;
    }
    let shown = c.get(2)?.as_str().trim();
    let mut tip = qty.clone();
    tip.base = qty.base * pct / 100.0;
    if !tip.base.is_finite() {
        return None;
    }
    tip.display = None;
    let tip_disp = display_qty(&tip);
    let mut total = qty.clone();
    total.base = qty.base * (1.0 + pct / 100.0);
    if !total.base.is_finite() {
        return None;
    }
    total.display = None;
    let total_disp = display_qty(&total);
    let title = format!("Total {total_disp}");
    Some(card_result(
        title.clone(),
        format!("Tip {tip_disp} on {shown}"),
        total_disp,
        q.to_string(),
        "tip",
        title,
        "result",
    ))
}

fn unit_factor(u: &str) -> Option<f64> {
    to_base(&normalize_unit(u)).map(|(f, _)| f)
}

fn is_unit(u: &str) -> bool {
    to_base(&normalize_unit(u)).is_some()
}

/// Parse a full expression (terms with + - * /), left-to-right with */ tighter.
fn parse_expr(s: &str) -> Option<(Qty, bool, bool, bool)> {
    let mut p = P::new(s);
    let (qty, op, unitful, frac) = parse_add(&mut p)?;
    p.skip_ws();
    if p.i != p.chars.len() {
        return None;
    }
    Some((qty, op, unitful, frac))
}

struct P {
    chars: Vec<char>,
    i: usize,
}

impl P {
    fn new(s: &str) -> Self {
        P {
            chars: s.chars().collect(),
            i: 0,
        }
    }
    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(c) if c.is_whitespace()) {
            self.i += 1;
        }
    }
    fn peek(&self) -> Option<char> {
        self.chars.get(self.i).copied()
    }
    fn peek2(&self) -> Option<char> {
        self.chars.get(self.i + 1).copied()
    }
}

fn parse_add(p: &mut P) -> Option<(Qty, bool, bool, bool)> {
    let (mut acc, mut op, mut unitful, mut frac) = parse_mul(p)?;
    loop {
        p.skip_ws();
        match p.peek() {
            Some('+') | Some('-') => {}
            _ => break,
        }
        let c = p.peek()?;
        p.i += 1;
        let (rhs, _, u2, f2) = parse_mul(p)?;
        op = true;
        unitful |= u2;
        frac |= f2;
        acc = add_sub(acc, rhs, c)?;
    }
    Some((acc, op, unitful, frac))
}

fn parse_mul(p: &mut P) -> Option<(Qty, bool, bool, bool)> {
    let (mut acc, mut unitful, mut frac) = parse_term(p)?;
    let mut op = false;
    loop {
        p.skip_ws();
        match p.peek() {
            Some('*') | Some('/') => {}
            _ => break,
        }
        let c = p.peek()?;
        p.i += 1;
        let (rhs, u2, f2) = parse_term(p)?;
        op = true;
        unitful |= u2;
        frac |= f2;
        acc = mul_div(acc, rhs, c)?;
    }
    Some((acc, op, unitful, frac))
}

/// Parse `[+-] number[/number] [unit][/unit]`.
/// Returns `(Qty, had_op=false, unitful, had_fraction)`.
fn parse_term(p: &mut P) -> Option<(Qty, bool, bool)> {
    p.skip_ws();
    let mut neg = false;
    match p.peek()? {
        '+' => p.i += 1,
        '-' => {
            p.i += 1;
            neg = true;
        }
        _ => {}
    }

    // Number: fraction (`1/2`) or decimal. A `/` after digits only counts as a
    // fraction when it's followed by another digit (else it's division).
    let mut num_s = String::new();
    while let Some(c) = p.peek() {
        if c.is_ascii_digit() || c == '.' {
            num_s.push(c);
            p.i += 1;
        } else {
            break;
        }
    }
    let mut had_fraction = false;
    if p.peek() == Some('/') && matches!(p.peek2(), Some(c) if c.is_ascii_digit()) {
        p.i += 1;
        num_s.push('/');
        while let Some(c) = p.peek() {
            if c.is_ascii_digit() || c == '.' {
                num_s.push(c);
                p.i += 1;
            } else {
                break;
            }
        }
        had_fraction = true;
    }
    if num_s.is_empty() {
        return None;
    }
    let num = parse_qty_number(&num_s)?;
    p.skip_ws();

    // Unit: letters (with optional ²-style trailing digit), then optional /unit.
    let mut u = String::new();
    loop {
        match p.peek() {
            Some(c) if c.is_ascii_alphabetic() || matches!(c, 'µ' | 'μ' | '°' | '²' | '³') => {
                u.push(c);
                p.i += 1;
            }
            Some(c) if c.is_ascii_digit() => {
                let test = format!("{u}{c}");
                if is_unit(&test) {
                    u.push(c);
                    p.i += 1;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }

    let mut den = String::new();
    if !u.is_empty()
        && p.peek() == Some('/')
        && matches!(p.peek2(), Some(c) if c.is_ascii_alphabetic())
    {
        p.i += 1;
        loop {
            match p.peek() {
                Some(c) if c.is_ascii_alphabetic() || matches!(c, 'µ' | 'μ' | '°' | '²' | '³') =>
                {
                    den.push(c);
                    p.i += 1;
                }
                Some(c) if c.is_ascii_digit() => {
                    let test = format!("{den}{c}");
                    if is_unit(&test) {
                        den.push(c);
                        p.i += 1;
                    } else {
                        break;
                    }
                }
                _ => break,
            }
        }
    }

    let mut value = if neg { -num } else { num };

    if u.is_empty() {
        return Some((
            Qty {
                base: value,
                cat: None,
                unit: None,
                display: None,
            },
            false,
            had_fraction,
        ));
    }
    if !den.is_empty() {
        // Compound unit: only length/time → speed (km/h, m/s…).
        let (fn_, cnum) = to_base(&normalize_unit(&u))?;
        let (fd, cden) = to_base(&normalize_unit(&den))?;
        if cnum != "length" || cden != "time" {
            return None;
        }
        if fd == 0.0 {
            return None;
        }
        value *= fn_ / fd;
        if !value.is_finite() {
            return None;
        }
        return Some((
            Qty {
                base: value,
                cat: Some("speed"),
                unit: Some(format!("{u}/{den}")),
                display: None,
            },
            true,
            had_fraction,
        ));
    }

    let (factor, cat) = to_base(&normalize_unit(&u))?;
    let base = value * factor;
    if !base.is_finite() {
        return None;
    }
    Some((
        Qty {
            base,
            cat: Some(cat),
            unit: Some(u),
            display: None,
        },
        true,
        had_fraction,
    ))
}

fn add_sub(a: Qty, b: Qty, op: char) -> Option<Qty> {
    if a.cat.is_none() || b.cat.is_none() || a.cat != b.cat {
        return None;
    }
    let base = if op == '+' {
        a.base + b.base
    } else {
        a.base - b.base
    };
    if !base.is_finite() {
        return None;
    }
    // Keep a bit-unit marker when both operands are bit units so
    // `200mb + 100mb` formats as `300 Mb`, while `200MB + 100MB` formats as `300 MB`.
    let unit = match (a.cat, a.unit.as_deref(), b.unit.as_deref()) {
        (Some("data") | Some("data_rate"), Some(ua), Some(ub)) => {
            let ca = normalize_unit(ua);
            let cb = normalize_unit(ub);
            if super::units::is_bit_unit(&ca) && super::units::is_bit_unit(&cb) {
                Some(ca)
            } else {
                None
            }
        }
        _ => None,
    };
    Some(Qty {
        base,
        cat: a.cat,
        unit,
        display: None,
    })
}

fn mul_div(a: Qty, b: Qty, op: char) -> Option<Qty> {
    match op {
        '*' => {
            if a.cat.is_none() {
                let base = a.base * b.base;
                if !base.is_finite() {
                    return None;
                }
                Some(Qty {
                    base,
                    cat: b.cat,
                    unit: b.unit,
                    display: None,
                })
            } else if b.cat.is_none() {
                let base = a.base * b.base;
                if !base.is_finite() {
                    return None;
                }
                Some(Qty {
                    base,
                    cat: a.cat,
                    unit: a.unit,
                    display: None,
                })
            } else {
                None
            }
        }
        '/' => {
            if b.cat.is_none() {
                if b.base == 0.0 {
                    return None;
                }
                let base = a.base / b.base;
                if !base.is_finite() {
                    return None;
                }
                Some(Qty {
                    base,
                    cat: a.cat,
                    unit: a.unit,
                    display: None,
                })
            } else if a.cat.is_none() {
                None
            } else if a.cat == Some("length") && b.cat == Some("time") {
                if b.base == 0.0 {
                    return None;
                }
                let base = a.base / b.base;
                if !base.is_finite() {
                    return None;
                }
                let unit_a = a.unit.clone().unwrap_or_else(|| "m".into());
                let b_secs = b.base;
                let af = unit_factor(&unit_a)?;
                let display = if matches!(b.unit.as_deref(), Some("s") | Some("ms")) {
                    let v = (a.base / af) / b_secs;
                    if !v.is_finite() {
                        return None;
                    }
                    format!("{} {}/s", format_number(v), unit_a)
                } else {
                    let v = (a.base / af) / (b_secs / 3600.0);
                    if !v.is_finite() {
                        return None;
                    }
                    format!("{} {}/h", format_number(v), unit_a)
                };
                Some(Qty {
                    base,
                    cat: Some("speed"),
                    unit: None,
                    display: Some(display),
                })
            } else if a.cat == b.cat {
                if b.base == 0.0 {
                    return None;
                }
                let base = a.base / b.base;
                if !base.is_finite() {
                    return None;
                }
                Some(Qty {
                    base,
                    cat: None,
                    unit: None,
                    display: None,
                })
            } else {
                None
            }
        }
        _ => None,
    }
}

fn display_qty(q: &Qty) -> String {
    if let Some(d) = &q.display {
        return d.clone();
    }
    match q.cat {
        None => format_number(q.base),
        Some("time") => super::duration::format_duration(q.base),
        Some(cat) => {
            if let Some(u) = &q.unit {
                if let Some(slash) = u.find('/') {
                    if let (Some(fn_), Some(fd)) =
                        (unit_factor(&u[..slash]), unit_factor(&u[slash + 1..]))
                    {
                        return format!("{} {}", format_number(q.base / (fn_ / fd)), u);
                    }
                }
            }
            smart_prefix_for(q.base, cat, q.unit.as_deref())
        }
    }
}

/// Pick the prefix that lands the value ≥ 1 (largest first); falls back to the
/// smallest prefix. `2km/5` → "400 m", `200MB * 10` → "2 GB", `200mb * 10` → "2 Gb".
#[allow(dead_code)]
fn smart_prefix(base: f64, cat: &str) -> String {
    smart_prefix_for(base, cat, None)
}

fn smart_prefix_for(base: f64, cat: &str, hint_unit: Option<&str>) -> String {
    if !base.is_finite() {
        return format_number(base);
    }
    let prefer_bits = hint_unit
        .map(normalize_unit)
        .is_some_and(|u| super::units::is_bit_unit(&u));
    let list: &[&str] = match cat {
        "length" => &["km", "m", "cm", "mm"],
        "mass" => &["t", "kg", "g", "mg"],
        "data" if prefer_bits => &["Pb", "Tb", "Gb", "Mb", "Kb", "b"],
        "data" => &["PB", "TB", "GB", "MB", "KB", "B"],
        "data_rate" if prefer_bits => &["Tbps", "Gbps", "Mbps", "Kbps", "bps"],
        "data_rate" => &["TB/s", "GB/s", "MB/s", "KB/s", "B/s"],
        // Descending by factor: tbsp/tsp sit above ml, otherwise unreachable.
        "volume" => &["gal", "l", "pt", "cup", "tbsp", "tsp", "ml"],
        "area" => &["km2", "ha", "acre", "m2", "ft2", "cm2", "mm2"],
        "speed" => &["km/h", "m/s"],
        "pressure" => &["atm", "bar", "psi", "kpa", "mmhg", "pa"],
        "energy" => &["kwh", "kcal", "wh", "btu", "kj", "cal", "j", "ev"],
        "power" => &["mw", "kw", "hp", "w"],
        "angle" => &["deg", "rad"],
        "frequency" => &["ghz", "mhz", "khz", "hz"],
        "time" => &["yr", "wk", "d", "h", "min", "s", "ms", "us"],
        _ => {
            // Unknown category: show raw value, never the category name.
            return format_number(base);
        }
    };
    let abs = base.abs();
    let mut chosen = *list.last().expect("non-empty");
    for u in list {
        if let Some((f, _)) = to_base(u) {
            if abs / f >= 1.0 {
                chosen = u;
                break;
            }
        }
    }
    let f = to_base(chosen).expect("known unit").0;
    format!("{} {}", format_number(base / f), chosen)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(q: &str) -> String {
        try_unit_math(q).expect(q).title
    }

    #[test]
    fn mul_div_by_number() {
        assert_eq!(t("200MB * 10"), "2 GB");
        assert_eq!(t("200mb * 10"), "2 Gb");
        assert_eq!(t("2km / 5"), "400 m");
        assert_eq!(t("2km/5"), "400 m");
        assert_eq!(t("2km ÷ 5"), "400 m");
        assert_eq!(t("1kg * 4"), "4 kg");
        assert_eq!(t("500g / 2"), "250 g");
        assert_eq!(t("2km×3"), "6 km");
        assert_eq!(t("5 * 2km"), "10 km");
        assert_eq!(t("100m / 2"), "50 m");
        assert_eq!(t("1m * 3"), "3 m");
    }

    #[test]
    fn add_sub_same_dimension() {
        assert_eq!(t("2m + 30cm"), "2.3 m");
        assert_eq!(t("1km + 500m"), "1.5 km");
        assert_eq!(t("5km + 2km"), "7 km");
        assert_eq!(t("2km - 500m"), "1.5 km");
        assert_eq!(t("200MB + 100MB"), "300 MB");
        assert_eq!(t("200mb + 100mb"), "300 Mb");
        assert_eq!(t("1GB - 512MB"), "488 MB");
        assert_eq!(t("100m + 5m"), "105 m");
    }

    #[test]
    fn pct_and_tip_of_units() {
        assert_eq!(t("15% of 2km"), "300 m");
        assert_eq!(t("10% of 200MB"), "20 MB");
        assert_eq!(t("10% of 200mb"), "20 Mb");
        assert_eq!(t("50% of 2h"), "1h");
        assert_eq!(t("tip 10% on 500g"), "Total 550 g");
    }

    #[test]
    fn fractions() {
        assert_eq!(t("1/2 cup"), "0.5 cup");
        // Fraction arithmetic keeps the result instead of dropping it.
        assert_eq!(t("1/2 cup + 1/2 cup"), "1 cup");
    }

    #[test]
    fn audit_b09_guards() {
        // Length/time divide-by-zero rejects instead of inf.
        assert!(try_unit_math("5km / 0h").is_none());
        assert!(try_unit_math("5km / 0s").is_none());
        // Overflow rejects instead of rendering inf.
        assert!(try_unit_math("1e308 m * 1e308").is_none());
        // Ambiguous single letters stay unresolved, any case.
        assert!(try_unit_math("100M").is_none());
        assert!(try_unit_math("1B").is_none());
        // Bare area/speed render instead of vanishing.
        assert!(try_unit_math("5 acre").is_some());
        assert!(try_unit_math("10 mph").is_some());
        // tbsp/tsp reachable after volume reorder (15ml = 1 tbsp).
        assert_eq!(t("2 tbsp + 1 tbsp"), "3 tbsp");
        // Pressure arithmetic shows units, never the category name.
        assert_eq!(t("2pa + 3pa"), "5 pa");
    }

    #[test]
    fn compound_units() {
        assert_eq!(t("5km / 2h"), "2.5 km/h");
        assert_eq!(t("60km/h * 2"), "120 km/h");
        assert_eq!(t("2km² / 2"), "1 km2");
        assert_eq!(t("4m2 * 3"), "12 m2");
    }

    #[test]
    fn bare_unit_values() {
        // Home-aware display: metric homes read SI, imperial homes US units.
        let metric = super::super::home::home_prefs().metric;
        let r = try_unit_math("5km").expect("5km");
        assert_eq!(r.title, if metric { "5000 m" } else { "3.1069 mi" });
        assert_eq!(r.conversion.as_ref().unwrap().right_badge, "base");
        let r = try_unit_math("2kg").expect("2kg");
        assert_eq!(r.title, if metric { "2000 g" } else { "4.4092 lb" });
        let r = try_unit_math("500g").expect("500g");
        assert_eq!(r.title, if metric { "0.5 kg" } else { "17.637 oz" });
        let r = try_unit_math("100MB").expect("100MB");
        assert_eq!(r.title, "100 MB");
        let r = try_unit_math("100mb").expect("100mb");
        assert_eq!(r.title, "100 Mb");
        let r = try_unit_math("5min").expect("5min");
        assert_eq!(r.title, "5min");
        let r = try_unit_math("15.5 cm").expect("decimal");
        assert_eq!(r.title, if metric { "0.155 m" } else { "6.1024 in" });
        // Ambiguous single-letter units stay unhandled here.
        assert!(try_unit_math("100m").is_none());
        assert!(try_unit_math("1b").is_none());
        assert!(try_unit_math("2t").is_none());
    }

    #[test]
    fn does_not_steal() {
        // Pure math stays in math provider.
        assert!(try_unit_math("2+2").is_none());
        assert!(try_unit_math("5k + 2k").is_none());
        assert!(try_unit_math("1/2").is_none());
        // Multi-token time → duration provider.
        assert!(try_unit_math("2h + 30m").is_none());
        assert!(try_unit_math("10h 30min").is_none());
        // Pure-number %/tip → math provider.
        assert!(try_unit_math("10% of 2k").is_none());
        assert!(try_unit_math("tip 15% on 2k").is_none());
        // Dates → datetime provider.
        assert!(try_unit_math("2026-08-15").is_none());
        // Temperature → conversion provider (no arithmetic).
        assert!(try_unit_math("20 c + 3 c").is_none());
    }
}
