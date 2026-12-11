//! Record-buffered publication: provider output is published by default with
//! known values and sensitive shapes redacted in place. Records that cannot be
//! redacted safely (invalid encoding, oversized, control characters, workflow
//! commands, key material) are withheld instead of ever falling back to raw.
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::Deserialize;
use serde_json::Value;
use zeroize::Zeroizing;

const RECORD_LIMIT: usize = 64 * 1024;
pub(crate) const WITHHELD: &str = "[Shaula: diagnostic withheld by publication policy]\n";

#[path = "operation_sanitize_diagnostics.rs"]
mod diagnostics;

#[derive(Default)]
pub(crate) struct SensitiveValues {
    values: Vec<Zeroizing<String>>,
    matcher: Option<aho_corasick::AhoCorasick>,
    bytes: usize,
    exhausted: bool,
}

impl SensitiveValues {
    pub(crate) fn withhold_all() -> Self {
        Self {
            exhausted: true,
            ..Self::default()
        }
    }

    pub(crate) fn from_input(value: &Value, env: &[(String, String)]) -> Self {
        let mut values = Self::default();
        // All string input bindings/parameters are treated conservatively as sensitive.
        if let Some(input) = value.get("shaula").or(Some(value)) {
            for key in [
                "jit_config",
                "bindings",
                "parameters",
                "setup_info",
                "forgejo_vm",
                "gitlab_vm",
            ] {
                if let Some(value) = input.get(key) {
                    values.collect(value, 0);
                }
            }
            // config.toml is collected per line above; the bare Runner token
            // and the full base64-encoded config (embedded in vm_bootstrap)
            // can also be echoed on their own.
            if let Some(config) = input
                .get("gitlab_vm")
                .and_then(|vm| vm.get("config_toml"))
                .and_then(Value::as_str)
            {
                let encoded = STANDARD.encode(config);
                if encoded.len() <= RECORD_LIMIT {
                    values.insert(encoded);
                }
            }
            if let Some(Ok(vm)) = input
                .get("gitlab_vm")
                .map(shaula_core::template::GitlabVmBootstrap::deserialize)
            {
                values.add(vm.token());
            }
            // Individual secrets inside vm_bootstrap are already collected via
            // jit_config / forgejo_vm / gitlab_vm; also redact the full encoded
            // script without indexing generic shell boilerplate lines.
            if let Some(script) = input
                .get("vm_bootstrap")
                .and_then(|vm| vm.get("launch_script"))
                .and_then(Value::as_str)
            {
                let encoded = STANDARD.encode(script);
                if encoded.len() <= RECORD_LIMIT {
                    values.insert(encoded);
                }
            }
        }
        for (name, value) in env {
            if !crate::http_backend::PUBLIC_SETTINGS.contains(&name.as_str()) {
                values.add(value);
            }
        }
        values.values.sort_by_key(|v| std::cmp::Reverse(v.len()));
        values.values.dedup_by(|a, b| a.as_str() == b.as_str());
        if !values.exhausted && !values.values.is_empty() {
            values.matcher = aho_corasick::AhoCorasick::builder()
                .match_kind(aho_corasick::MatchKind::LeftmostLongest)
                .build(values.values.iter().map(|v| v.as_str()))
                .ok();
        }
        values
    }

    fn collect(&mut self, value: &Value, depth: usize) {
        if depth > 12 || self.exhausted {
            self.exhausted = true;
            return;
        }
        match value {
            Value::String(text) => {
                self.add(text);
                if text.len() < 1024 * 1024 {
                    if let Ok(decoded) = STANDARD.decode(text) {
                        let decoded = Zeroizing::new(decoded);
                        if let Ok(text) = std::str::from_utf8(&decoded) {
                            self.add(text);
                            if let Ok(value) = serde_json::from_str(text) {
                                self.collect(&value, depth + 1);
                            }
                        }
                    }
                    if let Ok(nested) = serde_json::from_str::<Value>(text) {
                        if !matches!(nested, Value::String(_)) {
                            self.collect(&nested, depth + 1);
                        }
                    }
                }
            }
            Value::Array(values) => {
                for value in values {
                    self.collect(value, depth + 1);
                }
            }
            Value::Object(values) => {
                for value in values.values() {
                    self.collect(value, depth + 1);
                }
            }
            // Numbers are sizing/IDs, never credentials; redacting `2` in place
            // erased every digit of plan output, IDs and digests. Credentials
            // are strings and stay conservatively redacted above.
            _ => {}
        }
    }

    fn add(&mut self, text: &str) {
        if text.is_empty() || self.exhausted {
            return;
        }
        if text.len() > 1024 * 1024 {
            self.exhausted = true;
            return;
        }
        // A 1–3 character value or a boolean word cannot be a credential, and
        // redacting it in place erased every `1`/`true` in the log (GitHub JIT
        // `.runner` carries `"PoolId":"1"` and `"Ephemeral":"True"`).
        let trivial = |line: &str| {
            line.chars().count() < 4
                || line.eq_ignore_ascii_case("true")
                || line.eq_ignore_ascii_case("false")
        };
        for line in text.lines().filter(|line| !trivial(line)) {
            if line.len() <= RECORD_LIMIT {
                self.insert(line.to_string());
                self.insert(STANDARD.encode(line));
                self.insert(hex::encode(line));
                if let Ok(escaped) = serde_json::to_string(line) {
                    self.insert(escaped.trim_matches('"').to_string());
                }
            } else {
                self.exhausted = true;
            }
            if self.exhausted {
                break;
            }
        }
    }

    fn insert(&mut self, value: String) {
        let value = Zeroizing::new(value);
        if self.values.len() >= 4096 || self.bytes.saturating_add(value.len()) > 4 * 1024 * 1024 {
            self.exhausted = true;
        } else if !self.exhausted {
            self.bytes += value.len();
            self.values.push(value);
        }
    }
}

pub(crate) struct Sanitizer {
    pending: Zeroizing<Vec<u8>>,
    dropping: bool,
    values: std::sync::Arc<SensitiveValues>,
    diagnostics: diagnostics::Diagnostics,
}

impl Sanitizer {
    pub(crate) fn new(values: std::sync::Arc<SensitiveValues>) -> Self {
        Self {
            pending: Zeroizing::new(Vec::new()),
            dropping: false,
            values,
            diagnostics: diagnostics::Diagnostics::default(),
        }
    }

    /// Only complete records leave the sanitizer. The caller may then drop them.
    pub(crate) fn feed(&mut self, bytes: &[u8]) -> Vec<(String, bool)> {
        let mut result = Vec::new();
        for byte in bytes {
            if self.dropping {
                if *byte == b'\n' {
                    self.dropping = false;
                }
                continue;
            }
            self.pending.push(*byte);
            if self.pending.len() > RECORD_LIMIT {
                self.pending.clear();
                self.dropping = *byte != b'\n';
                result.push((WITHHELD.into(), true));
            } else if *byte == b'\n' {
                result.push(self.record());
            }
        }
        result
    }

    pub(crate) fn finish(&mut self, complete: bool) -> Option<(String, bool)> {
        if self.pending.is_empty() {
            return None;
        }
        if complete {
            Some(self.record())
        } else {
            self.pending.clear();
            Some((WITHHELD.into(), true))
        }
    }

    fn record(&mut self) -> (String, bool) {
        if self.values.exhausted {
            self.pending.clear();
            return (WITHHELD.into(), true);
        }
        let text = match std::str::from_utf8(&self.pending) {
            Ok(s) => s.to_owned(),
            Err(_) => {
                self.pending.clear();
                return (WITHHELD.into(), true);
            }
        };
        self.pending.clear();
        let text = match &self.values.matcher {
            Some(ac) if ac.is_match(&text) => {
                let mut out = String::with_capacity(text.len());
                ac.replace_all_with(&text, &mut out, |_, _, dst| {
                    dst.push_str("[REDACTED]");
                    true
                });
                out
            }
            Some(_) => text,
            None => {
                let mut out = text;
                for value in &self.values.values {
                    if out.contains(value.as_str()) {
                        out = out.replace(value.as_str(), "[REDACTED]");
                    }
                }
                out
            }
        };
        let text = text.trim_end_matches(['\r', '\n']);
        if text.is_empty() {
            return ("\n".into(), false);
        }
        if text.chars().any(|c| c.is_control() && c != '\t')
            || text.contains("##[")
            || diagnostics::actions_command(text)
        {
            return (WITHHELD.into(), true);
        }
        match self.diagnostics.line(text) {
            Some(line) => (format!("{line}\n"), false),
            None => (WITHHELD.into(), true),
        }
    }
}

#[cfg(test)]
#[path = "operation_sanitize_diagnostic_tests.rs"]
mod diagnostic_tests;

#[cfg(test)]
#[path = "operation_sanitize_tests.rs"]
mod tests;
