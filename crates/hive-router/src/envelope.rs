//! Wire-compatible mirror of `anix-proto::maildir` (RFC §4.3 + `Anix-X-*` extension headers).

use alloc::{borrow::ToOwned, collections::BTreeMap, format, string::String, vec::Vec};

use serde::{Deserialize, Serialize};

pub const MAX_EXTRA_HEADERS: usize = 32;
pub const MAX_EXTRA_HEADER_KEY_BYTES: usize = 64;
pub const MAX_EXTRA_HEADER_VAL_BYTES: usize = 1024;

/// Local media attachment carried via `Anix-Media: <mime> <path>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaAttachment {
    pub mime: String,
    pub path: String,
}

/// Normalize and validate an `Anix-X-*` extension header key into its canonical ASCII-lowercase
/// suffix (without `Anix-X-`).
pub fn normalize_x_header_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let suffix = if trimmed
        .get(..7)
        .is_some_and(|head| head.eq_ignore_ascii_case("anix-x-"))
    {
        &trimmed[7..]
    } else {
        trimmed
    };
    let bytes = suffix.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_EXTRA_HEADER_KEY_BYTES {
        return None;
    }
    if !bytes[0].is_ascii_alphanumeric() || !bytes[bytes.len() - 1].is_ascii_alphanumeric() {
        return None;
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_')
    {
        return None;
    }
    Some(suffix.to_ascii_lowercase())
}

/// Format a normalized or raw extension key into canonical wire header form (`Anix-X-Hop-Limit`).
pub fn format_x_header_name(raw_key: &str) -> Option<String> {
    let norm = normalize_x_header_key(raw_key)?;
    let mut out = String::with_capacity(7 + norm.len());
    out.push_str("Anix-X-");
    let mut cap_next = true;
    for ch in norm.chars() {
        if ch == '-' {
            out.push('-');
            cap_next = true;
        } else if cap_next {
            out.push(ch.to_ascii_uppercase());
            cap_next = false;
        } else {
            out.push(ch);
        }
    }
    Some(out)
}

/// Optional structured headers at the top of a Maildir message file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaildirHeaders {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub media: Vec<MediaAttachment>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, String>,
}

impl MaildirHeaders {
    pub fn is_empty(&self) -> bool {
        self.message_id.is_none()
            && self.reply_to.is_none()
            && self.in_reply_to.is_none()
            && self.from.is_none()
            && self.control.is_none()
            && self.exit_code.is_none()
            && self.media.is_empty()
            && self.extra.is_empty()
    }
}

/// Parsed Maildir message (optional `Anix-*:` headers + UTF-8 body).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaildirEnvelope {
    #[serde(default)]
    pub headers: MaildirHeaders,
    #[serde(default)]
    pub body: String,
}

impl MaildirEnvelope {
    pub fn format(&self) -> String {
        if self.headers.is_empty() {
            return self.body.clone();
        }
        let mut out = String::new();
        if let Some(ref v) = self.headers.message_id {
            out.push_str("Anix-Message-Id: ");
            out.push_str(&sanitize_header_val(v));
            out.push('\n');
        }
        if let Some(ref v) = self.headers.reply_to {
            out.push_str("Anix-Reply-To: ");
            out.push_str(&sanitize_header_val(v));
            out.push('\n');
        }
        if let Some(ref v) = self.headers.in_reply_to {
            out.push_str("Anix-In-Reply-To: ");
            out.push_str(&sanitize_header_val(v));
            out.push('\n');
        }
        if let Some(ref v) = self.headers.from {
            out.push_str("Anix-From: ");
            out.push_str(&sanitize_header_val(v));
            out.push('\n');
        }
        if let Some(ref v) = self.headers.control {
            out.push_str("Anix-Control: ");
            out.push_str(&sanitize_header_val(v));
            out.push('\n');
        }
        if let Some(code) = self.headers.exit_code {
            out.push_str(&format!("Anix-Exit-Code: {code}\n"));
        }
        for m in &self.headers.media {
            out.push_str("Anix-Media: ");
            out.push_str(&sanitize_header_val(&m.mime));
            out.push(' ');
            out.push_str(&sanitize_header_val(&m.path));
            out.push('\n');
        }
        for (k, v) in &self.headers.extra {
            if let Some(name) = format_x_header_name(k) {
                let clean = sanitize_header_val(v);
                if !clean.is_empty() && clean.len() <= MAX_EXTRA_HEADER_VAL_BYTES {
                    out.push_str(&name);
                    out.push_str(": ");
                    out.push_str(&clean);
                    out.push('\n');
                }
            }
        }
        out.push('\n');
        out.push_str(&self.body);
        out
    }

    pub fn parse(raw: &str, fallback_id: &str) -> Self {
        if !starts_with_anix_header(raw) {
            return Self {
                headers: MaildirHeaders {
                    message_id: Some(fallback_id.to_owned()),
                    ..Default::default()
                },
                body: raw.to_owned(),
            };
        }

        let mut headers = MaildirHeaders::default();
        let mut cursor = 0usize;
        let bytes = raw.as_bytes();
        let mut body_start = raw.len();

        while cursor < bytes.len() {
            let line_end = bytes[cursor..]
                .iter()
                .position(|&b| b == b'\n')
                .map(|rel| cursor + rel)
                .unwrap_or(bytes.len());
            let mut line = &raw[cursor..line_end];
            if let Some(stripped) = line.strip_suffix('\r') {
                line = stripped;
            }
            let next_cursor = if line_end < bytes.len() {
                line_end + 1
            } else {
                bytes.len()
            };

            if line.is_empty() {
                body_start = next_cursor;
                break;
            }

            if let Some((key, val)) = line.split_once(':') {
                let val = val.trim();
                match key.trim().to_ascii_lowercase().as_str() {
                    "anix-message-id" if !val.is_empty() => {
                        headers.message_id = Some(val.to_owned());
                    }
                    "anix-reply-to" if !val.is_empty() => {
                        headers.reply_to = Some(val.to_owned());
                    }
                    "anix-in-reply-to" if !val.is_empty() => {
                        headers.in_reply_to = Some(val.to_owned());
                    }
                    "anix-from" if !val.is_empty() => {
                        headers.from = Some(val.to_owned());
                    }
                    "anix-control" if !val.is_empty() => {
                        headers.control = Some(val.to_owned());
                    }
                    "anix-exit-code" => {
                        if let Ok(code) = val.parse::<i32>() {
                            headers.exit_code = Some(code);
                        }
                    }
                    "anix-media" => {
                        if let Some((mime, path)) = val.split_once(char::is_whitespace) {
                            let mime = mime.trim();
                            let path = path.trim();
                            if !mime.is_empty() && !path.is_empty() {
                                headers.media.push(MediaAttachment {
                                    mime: mime.to_owned(),
                                    path: path.to_owned(),
                                });
                            }
                        }
                    }
                    k if k.starts_with("anix-x-")
                        && !val.is_empty()
                        && val.len() <= MAX_EXTRA_HEADER_VAL_BYTES =>
                    {
                        if let Some(suffix) = normalize_x_header_key(k)
                            && (headers.extra.contains_key(&suffix)
                                || headers.extra.len() < MAX_EXTRA_HEADERS)
                        {
                            headers.extra.insert(suffix, val.to_owned());
                        }
                    }
                    _ => {}
                }
            }
            cursor = next_cursor;
        }

        if headers.message_id.is_none() {
            headers.message_id = Some(fallback_id.to_owned());
        }

        Self {
            headers,
            body: raw[body_start..].to_owned(),
        }
    }

    pub fn message_id(&self) -> &str {
        self.headers.message_id.as_deref().unwrap_or("")
    }
}

fn starts_with_anix_header(raw: &str) -> bool {
    let first_line = raw.lines().next().unwrap_or("").trim_end_matches('\r');
    let Some((key, _)) = first_line.split_once(':') else {
        return false;
    };
    let lower = key.trim().to_ascii_lowercase();
    lower.starts_with("anix-") && !lower.contains(char::is_whitespace)
}

fn sanitize_header_val(v: &str) -> String {
    v.replace(['\r', '\n'], " ").trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_roundtrips_headers_extra_and_utf8_body() {
        let mut headers = MaildirHeaders {
            from: Some("node-a".into()),
            message_id: Some("msg-42".into()),
            reply_to: Some("node-a".into()),
            ..Default::default()
        };
        headers
            .extra
            .insert("to".into(), "cap://code.review".into());
        headers.extra.insert("hop-limit".into(), "3".into());
        let env = MaildirEnvelope {
            headers,
            body: "你好\nWorld".into(),
        };

        let wire = env.format();
        let parsed = MaildirEnvelope::parse(&wire, "fallback");
        assert_eq!(parsed.headers.from.as_deref(), Some("node-a"));
        assert_eq!(parsed.headers.message_id.as_deref(), Some("msg-42"));
        assert_eq!(parsed.headers.reply_to.as_deref(), Some("node-a"));
        assert_eq!(
            parsed.headers.extra.get("to").map(String::as_str),
            Some("cap://code.review")
        );
        assert_eq!(
            parsed.headers.extra.get("hop-limit").map(String::as_str),
            Some("3")
        );
        assert_eq!(parsed.body, "你好\nWorld");
    }

    #[test]
    fn envelope_sanitizes_crlf_header_injection_and_handles_plain_body() {
        let env = MaildirEnvelope {
            headers: MaildirHeaders {
                from: Some("evil\r\nAnix-Control: cancel".into()),
                ..Default::default()
            },
            body: "payload".into(),
        };
        let wire = env.format();
        let parsed = MaildirEnvelope::parse(&wire, "fb-1");
        assert_eq!(parsed.headers.control, None);
        assert!(parsed.headers.from.as_deref().unwrap().contains("evil"));
        assert_eq!(parsed.message_id(), "fb-1");

        // Body without Anix-* headers is preserved verbatim with fallback message ID.
        let plain = MaildirEnvelope::parse("just plain text\nline 2", "fb-2");
        assert_eq!(plain.message_id(), "fb-2");
        assert_eq!(plain.body, "just plain text\nline 2");

        // Non-ASCII extension header key must return None safely instead of slicing mid-char.
        assert_eq!(normalize_x_header_key("中文的扩展头"), None);
        assert_eq!(
            normalize_x_header_key("Anix-X-Trace_Id"),
            Some("trace_id".into())
        );
    }
}
