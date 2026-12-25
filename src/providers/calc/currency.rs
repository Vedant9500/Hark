use crate::providers::fx::{format_grouped, format_money, normalize_currency, FxStore};
use crate::providers::{Action, ConversionView, ResultKind, SearchResult};
use once_cell::sync::Lazy;
use regex::Regex;
use std::borrow::Cow;

const CURRENCY_SYMS: &[char] = &[
    '$', '€', '£', '¥', '￥', '₹', '₩', '₽', '₺', '฿', '₫', '₱', '₪', '৳',
];

/// Rewrite currency symbols (`$100`, `100$`, `A$50`, `€ 20`, `1,000₹`, `Rs. 500`)
/// into space-separated ISO codes (`100 USD `, `50 AUD `, `20 EUR `, `1000 INR `,
/// `500 INR `) so downstream parsers see uniform tokens.
/// Fast path: no symbol, no comma, and no `rs` prefix → borrow (zero alloc).
pub(crate) fn normalize_money_query(q: &str) -> Cow<'_, str> {
    let has_sym = q.chars().any(|c| CURRENCY_SYMS.contains(&c));
    let has_num_comma = q.contains(',') && q.bytes().any(|b| b.is_ascii_digit());
    let has_rs_prefix = q.len() >= 3
        && (q.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("rs."))
            || q.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("rs ")));
    if !has_sym && !has_num_comma && !has_rs_prefix {
        return Cow::Borrowed(q);
    }

    let mut s = if has_num_comma {
        strip_thousands_commas(q)
    } else {
        q.to_string()
    };

    // Strip natural leading question wrapper ("how much is $100 in inr"?)
    // only handled in parse_currency_pair so we don't mutate non-currency queries.

    // Leading multi-char & single-char currency symbols: `A$100`, `$ 100`, `₹500`, `Rs. 500`
    static RE_SYM_BEFORE: Lazy<Regex> = Lazy::new(|| {
        Regex::new(
            r"(?i)(AU\$|CA\$|HK\$|NZ\$|A\$|C\$|S\$|[$€£¥￥₹₩₽₺฿₫₱₪৳]|Rs\.?)\s*([+-]?\d+(?:\.\d+)?)",
        )
        .unwrap()
    });
    s = RE_SYM_BEFORE
        .replace_all(&s, |c: &regex::Captures<'_>| {
            let sym = c.get(1).unwrap().as_str();
            let num = c.get(2).unwrap().as_str();
            if let Some(code) = normalize_currency(sym) {
                format!("{num} {code} ")
            } else {
                c.get(0).unwrap().as_str().to_string()
            }
        })
        .into_owned();

    // Trailing currency symbol: `100$`, `100 $`, `50€`, `100$inr`, `100₹ to usd`.
    // NOTE: no `\b` after the symbol — `$`/`€`/`₹` are non-word chars, so `\b`
    // never matched at end-of-string or before whitespace!
    static RE_SYM_AFTER: Lazy<Regex> = Lazy::new(|| {
        Regex::new(r"([+-]?\d+(?:\.\d+)?)\s*(AU\$|CA\$|HK\$|NZ\$|A\$|C\$|S\$|[$€£¥￥₹₩₽₺฿₫₱₪৳])")
            .unwrap()
    });
    s = RE_SYM_AFTER
        .replace_all(&s, |c: &regex::Captures<'_>| {
            let num = c.get(1).unwrap().as_str();
            let sym = c.get(2).unwrap().as_str();
            if let Some(code) = normalize_currency(sym) {
                format!("{num} {code} ")
            } else {
                c.get(0).unwrap().as_str().to_string()
            }
        })
        .into_owned();

    // Standalone target/source currency symbols (`100 usd to €`, `$ -> ₹`, `to ₹`)
    if s.chars().any(|c| CURRENCY_SYMS.contains(&c)) {
        let mut out = String::with_capacity(s.len() + 8);
        let chars: Vec<char> = s.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            let ch = chars[i];
            if CURRENCY_SYMS.contains(&ch) {
                let mut buf = [0u8; 4];
                if let Some(code) = normalize_currency(ch.encode_utf8(&mut buf)) {
                    if !out.ends_with(' ') && !out.is_empty() {
                        out.push(' ');
                    }
                    out.push_str(code);
                    if i + 1 < chars.len() && chars[i + 1] != ' ' {
                        out.push(' ');
                    }
                    i += 1;
                    continue;
                }
            }
            out.push(ch);
            i += 1;
        }
        s = out;
    }

    Cow::Owned(s)
}

/// Remove commas that sit strictly between digits (`1,000.50` → `1000.50`).
fn strip_thousands_commas(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    for (i, &b) in bytes.iter().enumerate() {
        if b == b','
            && i > 0
            && i + 1 < bytes.len()
            && bytes[i - 1].is_ascii_digit()
            && bytes[i + 1].is_ascii_digit()
        {
            continue;
        }
        // Safe to push non-ASCII bytes via char iteration below if non-ASCII
        if b < 0x80 {
            out.push(b as char);
        } else {
            // Re-run char-safe path for multi-byte strings
            return strip_thousands_commas_utf8(s);
        }
    }
    out
}

fn strip_thousands_commas_utf8(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    for i in 0..chars.len() {
        let ch = chars[i];
        if ch == ','
            && i > 0
            && i + 1 < chars.len()
            && chars[i - 1].is_ascii_digit()
            && chars[i + 1].is_ascii_digit()
        {
            continue;
        }
        out.push(ch);
    }
    out
}

/// Strip natural conversational prefixes (`how much is`, `convert`, `what is`)
/// from a normalized currency query.
fn strip_currency_filler(q: &str) -> &str {
    let t = q.trim().trim_end_matches('?').trim();
    let low = t.to_ascii_lowercase();
    for p in [
        "how much is ",
        "how much are ",
        "convert ",
        "what is ",
        "what's ",
    ] {
        if low.get(..p.len()).is_some_and(|s| s == p) {
            return t[p.len()..].trim();
        }
    }
    t
}

/// Flexible currency-pair parser:
/// - `100 usd to inr`, `100usd to inr`, `100usd->inr`, `100 usd=inr`
/// - `100 usd / inr`, `100 usd into inr`, `100 usd as inr`, `100 usd inr`
/// - `usd to inr`, `usd/inr`, `usd->inr`, `usd inr` (defaults amount to 1)
/// - `1.5k usd to inr`, `1,000 usd in inr`, `100usd2inr`
fn parse_currency_pair(q: &str) -> Option<(f64, &'static str, &'static str)> {
    let t = strip_currency_filler(q);
    if t.is_empty() {
        return None;
    }

    // 1) Amount + source + optional connector (any whitespace) + target
    static RE_WITH_AMOUNT: Lazy<Regex> = Lazy::new(|| {
        Regex::new(concat!(
            r"(?i)^\s*([+-]?\d+(?:\.\d+)?(?:/\d+)?(?:\s*(?:thousands?|millions?|billions?|trillions?|hundreds?|mil|bn|tn|lakh|lac|lacs|crore|crores|k|cr|crs))?)\s*",
            r"([a-zA-Z]{2,10})\s*",
            r"(?:(?:->|=>|→|=|/|\b(?:to|in|into|as|vs)\b)\s*)?",
            r"([a-zA-Z]{2,10})\s*$",
        ))
        .unwrap()
    });
    if let Some(c) = RE_WITH_AMOUNT.captures(t) {
        let val = super::util::parse_amount(c.get(1)?.as_str())?;
        let from_raw = c.get(2)?.as_str();
        let to_raw = c.get(3)?.as_str();
        if let (Some(from), Some(to)) = (normalize_currency(from_raw), normalize_currency(to_raw)) {
            return Some((val, from, to));
        }
    }

    // 2) Compact `100usd2inr` (digit `2` used as "to" between two 3-letter ISO codes)
    static RE_TO_TWO: Lazy<Regex> = Lazy::new(|| {
        Regex::new(r"(?i)^\s*([+-]?\d+(?:\.\d+)?)\s*([a-zA-Z]{3})\s*2\s*([a-zA-Z]{3})\s*$").unwrap()
    });
    if let Some(c) = RE_TO_TWO.captures(t) {
        let val = super::util::parse_amount(c.get(1)?.as_str())?;
        let from = normalize_currency(c.get(2)?.as_str())?;
        let to = normalize_currency(c.get(3)?.as_str())?;
        return Some((val, from, to));
    }

    // 3) No-amount pair: `usd to inr`, `usd/inr`, `usd->inr`, `usd inr`
    static RE_BARE_PAIR: Lazy<Regex> = Lazy::new(|| {
        Regex::new(concat!(
            r"(?i)^\s*([a-zA-Z]{3,10})\s*",
            r"(?:->|=>|→|=|/|\s+(?:to|in|into|as|vs)\s+|\s+)",
            r"([a-zA-Z]{3,10})\s*$",
        ))
        .unwrap()
    });
    if let Some(c) = RE_BARE_PAIR.captures(t) {
        let from = normalize_currency(c.get(1)?.as_str())?;
        let to = normalize_currency(c.get(2)?.as_str())?;
        return Some((1.0, from, to));
    }

    None
}

/// Currency-shaped partial query: `100 usd to`, `100usd->`, `10 usd in i`, `$100 to eu`
fn parse_currency_partial(q: &str) -> Option<(f64, &'static str, String)> {
    let t = strip_currency_filler(q);
    static RE_PARTIAL: Lazy<Regex> = Lazy::new(|| {
        Regex::new(concat!(
            r"(?i)^\s*([+-]?\d+(?:\.\d+)?(?:/\d+)?(?:\s*(?:thousands?|millions?|billions?|trillions?|hundreds?|mil|bn|tn|lakh|lac|lacs|crore|crores|k|cr|crs))?)\s*",
            r"([a-zA-Z]{2,10})\s*",
            r"(?:->|=>|→|=|/|\b(?:to|in|into|as)\b)\s*",
            r"([a-zA-Z]*)\s*$",
        ))
        .unwrap()
    });
    let caps = RE_PARTIAL.captures(t)?;
    let value = super::util::parse_amount(caps.get(1)?.as_str())?;
    let from = normalize_currency(caps.get(2)?.as_str())?;
    let to_prefix = caps.get(3).map(|m| m.as_str()).unwrap_or("").trim();
    Some((value, from, to_prefix.to_string()))
}

/// Currency-shaped query for the search-bar mode icon and plain-text bypass:
/// `100 usd to inr`, `100usd->inr`, `$100`, `usd inr`, `eur/usd`.
pub(crate) fn looks_like_currency_query(q: &str) -> bool {
    let norm = normalize_money_query(q);
    parse_currency_pair(&norm).is_some()
        || parse_currency_partial(&norm).is_some()
        || parse_currency_home(&norm).is_some()
}

fn parse_currency_home(q: &str) -> Option<(f64, &'static str)> {
    static RE: Lazy<Regex> = Lazy::new(|| {
        Regex::new(r"(?i)^\s*([+-]?\d+(?:\.\d+)?(?:/\d+)?(?:\s*(?:thousands?|millions?|billions?|trillions?|hundreds?|mil|bn|tn|lakh|lac|lacs|crore|crores|k|cr|crs))?)\s*([a-zA-Z]{3})\s*$")
            .unwrap()
    });
    let caps = RE.captures(strip_currency_filler(q))?;
    let value = super::util::parse_amount(caps.get(1)?.as_str())?;
    let from = normalize_currency(caps.get(2)?.as_str())?;
    Some((value, from))
}

pub(crate) fn try_currency(q: &str, fx: &FxStore) -> Option<SearchResult> {
    let (value, from, to) = parse_currency_pair(q)?;
    fx_result(value, from, to, fx)
}

pub(crate) fn try_currency_predict(q: &str, fx: &FxStore) -> Option<SearchResult> {
    let (value, from, to_prefix) = parse_currency_partial(q)?;
    // Exact target already handled by try_currency
    if !to_prefix.is_empty() && normalize_currency(&to_prefix).is_some() {
        return None;
    }
    let to = predict_currency(&to_prefix, from)?;
    if to == from && !to_prefix.is_empty() {
        return None;
    }
    fx_result(value, from, to, fx)
}

pub(crate) fn try_currency_home(q: &str, fx: &FxStore) -> Option<SearchResult> {
    let (value, from) = parse_currency_home(q)?;
    let home = super::home::home_currency();
    let to = if from == home {
        if home == "USD" {
            "EUR"
        } else {
            "USD"
        }
    } else {
        home
    };
    if to == from {
        return None;
    }
    let mut r = fx_result(value, from, to, fx)?;
    r.score = 10_400;
    Some(r)
}

fn format_input_amount(value: f64) -> String {
    if value.abs() < 1e15 && (value - value.round()).abs() < 1e-9 * value.abs().max(1.0) {
        format_grouped(value.round(), 0)
    } else {
        let s = format_grouped(value, 2);
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

pub(crate) fn fx_result(value: f64, from: &str, to: &str, fx: &FxStore) -> Option<SearchResult> {
    let left_num = format_input_amount(value);
    let Some((result, meta)) = fx.convert(value, from, to) else {
        // Don't silently disappear when the user clearly asked for a currency
        // pair (e.g. cold first run or newly added currency refreshing in bg).
        return Some(SearchResult {
            id: format!("fx:pending:{value}:{from}:{to}"),
            title: "Updating rates…".into(),
            subtitle: format!("{left_num} {from} → {to} · fetching live FX rates"),
            kind: ResultKind::Conversion,
            score: 10_450,
            icon: Some("accessories-calculator".into()),
            action: Action::Copy(format!("{left_num} {from}")),
            conversion: Some(ConversionView {
                left_title: format!("{left_num} {from}"),
                left_badge: from.to_string(),
                right_title: "Updating…".into(),
                right_badge: format!("{to} · fetching rates"),
            }),
            matched: None,
        });
    };
    let title = format_money(result, to);
    let rate_hint = if from != to && value.abs() > 0.0 && (result / value).is_finite() {
        let unit = result / value;
        if unit >= 1.0 {
            format!("1 {from} = {:.2} {to}", unit)
        } else {
            format!("1 {from} = {:.4} {to}", unit)
        }
    } else {
        String::new()
    };
    let right_badge = if rate_hint.is_empty() {
        format!("{to} · {meta}")
    } else {
        format!("{rate_hint} · {meta}")
    };
    Some(SearchResult {
        id: format!("fx:{value}:{from}:{to}"),
        title: title.clone(),
        subtitle: format!("{left_num} {from} → {to} · {meta}"),
        kind: ResultKind::Conversion,
        score: 10_500,
        icon: Some("accessories-calculator".into()),
        action: Action::Copy(title.clone()),
        conversion: Some(ConversionView {
            left_title: format!("{left_num} {from}"),
            left_badge: from.to_string(),
            right_title: title,
            right_badge,
        }),
        matched: None,
    })
}

pub(crate) fn predict_currency(prefix: &str, from: &str) -> Option<&'static str> {
    const CODES: &[&str] = &[
        "USD", "EUR", "GBP", "INR", "JPY", "CNY", "AUD", "CAD", "CHF", "HKD", "SGD", "KRW", "MXN",
        "BRL", "ZAR", "SEK", "NOK", "DKK", "PLN", "TRY", "RUB", "AED", "SAR", "QAR", "KWD", "BHD",
        "OMR", "JOD", "THB", "NZD", "TWD", "ILS", "PKR", "BDT", "LKR", "NPR", "VND", "IDR", "PHP",
        "MYR", "EGP", "NGN", "KES", "CLP", "COP", "PEN", "ARS", "UAH", "CZK", "HUF", "RON", "BGN",
        "ISK",
    ];
    // Aliases for prediction
    const ALIASES: &[(&str, &str)] = &[
        ("dollar", "USD"),
        ("dollars", "USD"),
        ("euro", "EUR"),
        ("euros", "EUR"),
        ("pound", "GBP"),
        ("pounds", "GBP"),
        ("sterling", "GBP"),
        ("rupee", "INR"),
        ("rupees", "INR"),
        ("yen", "JPY"),
        ("yuan", "CNY"),
        ("won", "KRW"),
        ("dirham", "AED"),
        ("riyal", "SAR"),
        ("ruble", "RUB"),
        ("franc", "CHF"),
        ("peso", "MXN"),
        ("real", "BRL"),
        ("rand", "ZAR"),
        ("baht", "THB"),
        ("taka", "BDT"),
        ("shekel", "ILS"),
        ("lira", "TRY"),
        ("naira", "NGN"),
        ("dong", "VND"),
        ("ringgit", "MYR"),
        ("rupiah", "IDR"),
    ];
    let p = prefix.to_lowercase();
    if p.is_empty() {
        // Bare `10usd to` (no target): convert to the home currency
        // (`10usd` → INR in India), else fall back to USD.
        let home = super::home::home_currency();
        return Some(if from == home {
            if home == "USD" {
                "EUR"
            } else {
                "USD"
            }
        } else {
            home
        });
    }
    // Prefer ISO code prefix match over long aliases when typing 1–3 letters
    let mut code_hits: Vec<&&str> = CODES
        .iter()
        .filter(|c| c.to_lowercase().starts_with(&p))
        .collect();
    code_hits.sort_by_key(|c| c.len());
    if let Some(code) = code_hits.first() {
        return Some(**code);
    }
    // Alias prefix match (pou → pound → GBP)
    let mut alias_hits: Vec<(&str, &str)> = ALIASES
        .iter()
        .copied()
        .filter(|(a, _)| a.starts_with(&p) || p.starts_with(a))
        .collect();
    alias_hits.sort_by_key(|(a, _)| a.len());
    alias_hits.first().map(|(_, code)| *code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn store() -> FxStore {
        let mut rates = HashMap::new();
        rates.insert("USD".into(), 1.1);
        rates.insert("EUR".into(), 1.0);
        rates.insert("INR".into(), 99.0);
        rates.insert("GBP".into(), 0.85);
        rates.insert("AED".into(), 4.04);
        rates.insert("JPY".into(), 170.0);
        FxStore::with_cache("EUR", "2026-12-23", rates)
    }

    #[test]
    fn bare_currency_converts_to_home() {
        let home = crate::providers::calc::home::home_currency();
        let mut rates = HashMap::new();
        rates.insert("USD".into(), 1.1);
        rates.insert("EUR".into(), 1.0);
        rates.insert(home.to_string(), 90.0);
        let store = crate::providers::fx::FxStore::with_cache("EUR", "2026-08-05", rates);
        let r = try_currency_home("10usd", &store).expect("bare usd");
        let badge = r.conversion.as_ref().unwrap().right_badge.clone();
        assert!(badge.contains(home) || badge.contains("EUR"), "{badge}");
        // With an explicit target the home default stays out of the way.
        assert!(try_currency_home("10usd to eur", &store).is_none());
    }

    #[test]
    fn flexible_spacing_symbols_and_commas() {
        let fx = store();
        for q in [
            "100usd to inr",
            "100 usd to inr",
            "100usd->inr",
            "100 usd -> inr",
            "100usd=inr",
            "100 usd/inr",
            "100 usd inr",
            "100usd inr",
            "100usd2inr",
            "$100 to inr",
            "$100 inr",
            "$100inr",
            "100$ to inr",
            "100$ inr",
            "100$->₹",
            "$ 100 in ₹",
            "100 usd to ₹",
            "how much is $100 in inr?",
            "convert 100 usd to inr",
        ] {
            let norm = normalize_money_query(q);
            let r = try_currency(&norm, &fx)
                .unwrap_or_else(|| panic!("failed to parse: {q} (norm={norm})"));
            assert_eq!(r.title, "9,000.00 INR", "query={q} norm={norm}");
        }
        // Commas in amount
        let norm = normalize_money_query("1,000 usd to inr");
        assert_eq!(try_currency(&norm, &fx).unwrap().title, "90,000.00 INR");
        // Trailing symbol bare currency (old `\b` bug!)
        let norm = normalize_money_query("100$");
        assert!(try_currency_home(&norm, &fx).is_some(), "norm={norm}");
        let norm = normalize_money_query("50€");
        assert!(try_currency_home(&norm, &fx).is_some(), "norm={norm}");
        // Bare pair defaults to 1
        let norm = normalize_money_query("usd to inr");
        assert_eq!(try_currency(&norm, &fx).unwrap().title, "90.00 INR");
        let norm = normalize_money_query("usd/inr");
        assert_eq!(try_currency(&norm, &fx).unwrap().title, "90.00 INR");
        let norm = normalize_money_query("usd inr");
        assert_eq!(try_currency(&norm, &fx).unwrap().title, "90.00 INR");
        // Newly supported currencies like AED work
        let norm = normalize_money_query("100 aed to inr");
        assert!(try_currency(&norm, &fx).is_some());
    }

    #[test]
    fn missing_rate_shows_updating_placeholder() {
        let fx = store();
        let r = try_currency("100 usd to pkr", &fx).expect("pending card");
        assert_eq!(r.title, "Updating rates…");
    }

    #[test]
    fn non_currency_queries_not_stolen() {
        let fx = store();
        for q in ["100m / 2", "10/2", "firefox", "zed", "whatsapp", "2 in 1"] {
            let norm = normalize_money_query(q);
            assert!(try_currency(&norm, &fx).is_none(), "stole {q}");
        }
    }
}
