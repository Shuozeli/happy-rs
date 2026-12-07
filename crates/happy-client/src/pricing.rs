//! `utils/pricing.ts`: per-million-token USD prices for usage reports.

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Price {
    pub input: f64,
    pub output: f64,
    pub cache_write: f64,
    pub cache_read: f64,
}

const fn p(input: f64, output: f64, cache_write: f64, cache_read: f64) -> Price {
    Price { input, output, cache_write, cache_read }
}

pub const PRICING: &[(&str, Price)] = &[
    ("claude-4.5-opus", p(5.0, 25.0, 6.25, 0.50)),
    ("claude-4.1-opus", p(15.0, 75.0, 18.75, 1.50)),
    ("claude-4-opus", p(15.0, 75.0, 18.75, 1.50)),
    ("claude-4.5-sonnet", p(3.0, 15.0, 3.75, 0.30)),
    ("claude-4-sonnet", p(3.0, 15.0, 3.75, 0.30)),
    ("claude-4.5-haiku", p(1.0, 5.0, 1.25, 0.10)),
    ("claude-3-opus-20240229", p(15.0, 75.0, 18.75, 1.5)),
    ("claude-3-sonnet-20240229", p(3.0, 15.0, 3.75, 0.3)),
    ("claude-3-5-sonnet-20240620", p(3.0, 15.0, 3.75, 0.3)),
    ("claude-3-5-sonnet-20241022", p(3.0, 15.0, 3.75, 0.3)),
    ("claude-3-haiku-20240307", p(0.25, 1.25, 0.3125, 0.025)),
    ("claude-3-5-haiku-20241022", p(0.8, 4.0, 1.0, 0.08)),
];

fn get(id: &str) -> Price {
    PRICING.iter().find(|(k, _)| *k == id).map(|(_, p)| *p).unwrap()
}

/// `calculateCost(usage, model)` model resolution.
pub fn price_for(model: Option<&str>) -> Price {
    if let Some(m) = model {
        if let Some((_, p)) = PRICING.iter().find(|(k, _)| *k == m) {
            return *p;
        }
    }
    let m = model.unwrap_or("");
    if m.contains("opus") {
        get(if m.contains("4.5") { "claude-4.5-opus" } else if m.contains("4.1") { "claude-4.1-opus" } else if m.contains('4') { "claude-4-opus" } else { "claude-3-opus-20240229" })
    } else if m.contains("sonnet") {
        get(if m.contains("4.5") { "claude-4.5-sonnet" } else if m.contains('4') { "claude-4-sonnet" } else { "claude-3-5-sonnet-20241022" })
    } else if m.contains("haiku") {
        get(if m.contains("4.5") { "claude-4.5-haiku" } else if m.contains("3.5") { "claude-3-5-haiku-20241022" } else { "claude-3-haiku-20240307" })
    } else {
        get("claude-3-5-sonnet-20241022")
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cost {
    pub total: f64,
    pub input: f64,
    pub output: f64,
}

pub fn calculate_cost(input: u64, output: u64, cache_creation: u64, cache_read: u64, model: Option<&str>) -> Cost {
    let p = price_for(model);
    let m = 1_000_000.0;
    let input_cost = input as f64 / m * p.input + cache_creation as f64 / m * p.cache_write + cache_read as f64 / m * p.cache_read;
    let output_cost = output as f64 / m * p.output;
    Cost { total: input_cost + output_cost, input: input_cost, output: output_cost }
}
