//! `[server.headers]`: what is added to, replaced on or taken from every response.

use std::collections::BTreeMap;

/// What happens to one header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderRule {
    /// The response carries this value, whatever it said before.
    Set(String),
    /// The response carries this value unless it already has the header.
    Default(String),
    /// The response does not carry the header.
    Remove,
}

/// The names a rule may not touch: they describe how the body is framed or the connection is used,
/// so changing one breaks the response rather than describing it differently. `status` is how a
/// FastCGI response says its status line.
const REFUSED: &[&str] = &[
    "connection",
    "content-encoding",
    "content-length",
    "content-range",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "status",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// The rules one site answers under, at most one per header.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResponseHeaders {
    /// Keyed by the lower-cased name; the name as written is what goes on the wire.
    rules: BTreeMap<String, (String, HeaderRule)>,
}

/// Whether `name` is a header a table may name: an RFC 9110 token that does not frame the
/// response or the connection.
///
/// Shared by `[server.headers]` and the forward-auth `copy_headers`/`user_header` lists, which copy
/// a response header into a request and must refuse the same framing headers a response rule may
/// not touch.
pub fn check_configurable_header(name: &str) -> Result<(), String> {
    let is_token = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b));
    if !is_token {
        return Err(format!("{name:?} is not a header name"));
    }
    let lower = name.to_ascii_lowercase();
    if REFUSED.contains(&lower.as_str()) {
        return Err(format!(
            "{name} frames the response or the connection and is not configurable"
        ));
    }
    Ok(())
}

impl ResponseHeaders {
    /// Add one rule, refusing a name or value that cannot be sent and a second rule for a name.
    pub fn add(&mut self, name: &str, rule: HeaderRule) -> Result<(), String> {
        check_configurable_header(name)?;
        let lower = name.to_ascii_lowercase();
        if let HeaderRule::Set(value) | HeaderRule::Default(value) = &rule {
            if !value
                .bytes()
                .all(|b| b == b'\t' || (b' '..=b'~').contains(&b))
            {
                return Err(format!("the value of {name} must be printable ASCII"));
            }
        }
        if self.rules.insert(lower, (name.to_string(), rule)).is_some() {
            return Err(format!("{name} is given two rules"));
        }
        Ok(())
    }

    /// These rules with a site's laid over them, header by header.
    #[must_use]
    pub fn overlaid_with(&self, site: &ResponseHeaders) -> ResponseHeaders {
        let mut rules = self.rules.clone();
        rules.extend(site.rules.clone());
        ResponseHeaders { rules }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Every rule, with the header's name as written.
    pub fn rules(&self) -> impl Iterator<Item = (&str, &HeaderRule)> {
        self.rules
            .values()
            .map(|(name, rule)| (name.as_str(), rule))
    }

    /// Apply the rules to a FastCGI response's header list, keeping `Status` first.
    pub fn apply_to_cgi(&self, headers: &mut Vec<(Vec<u8>, Vec<u8>)>) {
        for (name, rule) in self.rules() {
            let same = |other: &[u8]| other.eq_ignore_ascii_case(name.as_bytes());
            let value = match rule {
                HeaderRule::Default(value) if !headers.iter().any(|(n, _)| same(n)) => value,
                HeaderRule::Default(_) => continue,
                HeaderRule::Set(value) => {
                    headers.retain(|(n, _)| !same(n));
                    value
                }
                HeaderRule::Remove => {
                    headers.retain(|(n, _)| !same(n));
                    continue;
                }
            };
            headers.push((name.as_bytes().to_vec(), value.as_bytes().to_vec()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(entries: &[(&str, HeaderRule)]) -> ResponseHeaders {
        let mut headers = ResponseHeaders::default();
        for (name, rule) in entries {
            headers.add(name, rule.clone()).expect("a usable rule");
        }
        headers
    }

    #[test]
    fn each_rule_does_its_own_thing_to_a_cgi_response() {
        let pair = |n: &str, v: &str| (n.as_bytes().to_vec(), v.as_bytes().to_vec());
        let mut headers = vec![
            pair("Status", "200 OK"),
            pair("x-frame-options", "SAMEORIGIN"),
            pair("X-Powered-By", "PHP"),
            pair("Referrer-Policy", "origin"),
        ];
        rules(&[
            ("X-Frame-Options", HeaderRule::Set("DENY".into())),
            ("x-powered-by", HeaderRule::Remove),
            ("Referrer-Policy", HeaderRule::Default("same-origin".into())),
            (
                "X-Content-Type-Options",
                HeaderRule::Default("nosniff".into()),
            ),
        ])
        .apply_to_cgi(&mut headers);
        assert_eq!(
            headers,
            vec![
                pair("Status", "200 OK"),
                pair("Referrer-Policy", "origin"),
                pair("X-Content-Type-Options", "nosniff"),
                pair("X-Frame-Options", "DENY"),
            ]
        );
    }

    #[test]
    fn a_rule_that_would_break_a_response_is_refused() {
        let mut headers = ResponseHeaders::default();
        for name in [
            "Content-Length",
            "transfer-encoding",
            "Status",
            "bad name",
            "",
        ] {
            assert!(headers.add(name, HeaderRule::Remove).is_err(), "{name:?}");
        }
        let split = HeaderRule::Set("a\r\nSet-Cookie: x".into());
        assert!(headers.add("X-A", split).is_err());
        assert!(headers.add("X-A", HeaderRule::Remove).is_ok());
        assert!(headers.add("x-a", HeaderRule::Remove).is_err());
    }
}
