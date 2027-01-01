use serde_json::Value;

pub fn parse_rate_mbps(value: Option<&str>) -> f64 {
    let Some(raw) = value else { return 0.0; };
    let s = raw.trim().to_lowercase();
    if s.is_empty() || s == "0" || s == "none" || s == "unlimited" {
        return 0.0;
    }
    let num_end = s.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(s.len());
    let num: f64 = match s[..num_end].parse() {
        Ok(v) => v,
        Err(_) => return 0.0,
    };
    let rest = s[num_end..].trim();
    let mult = if rest.starts_with('g') {
        1000.0
    } else if rest.starts_with('m') {
        1.0
    } else if rest.starts_with('k') {
        0.001
    } else {
        0.000001
    };
    num * mult
}

pub fn format_rate_mbps(value: f64) -> String {
    if (value.fract()).abs() < 1e-9 {
        format!("{}Mbit", value as i64)
    } else {
        format!("{}Mbit", value)
    }
}

pub fn limit_value(value: Option<&Value>, label: &str) -> Result<f64, String> {
    let Some(v) = value else { return Ok(0.0); };
    if v.is_null() {
        return Ok(0.0);
    }
    let n = match v {
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        Value::String(s) if s.trim().is_empty() => return Ok(0.0),
        Value::String(s) => s
            .trim()
            .parse::<f64>()
            .map_err(|_| format!("{label} must be a number in Mbps."))?,
        _ => return Err(format!("{label} must be a number in Mbps.")),
    };
    if !n.is_finite() || n < 0.0 || n > 100000.0 {
        return Err(format!("{label} must be between 0 and 100000 Mbps."));
    }
    Ok(n)
}

pub fn num_f64(value: &Value, key: &str, default: f64) -> f64 {
    value.get(key).and_then(|v| {
        if let Some(n) = v.as_f64() { Some(n) } else { v.as_str().and_then(|s| s.trim().parse().ok()) }
    }).unwrap_or(default)
}
