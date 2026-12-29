//! `knicks export`: the whole site as one HTML file that needs no server.
//! The built page (`npm run build`) goes in with its script and stylesheet
//! inlined, and every document the API would serve goes in as
//! `window.__KNICKS__`, which the page reads instead of fetching.

use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use sha2::{Digest, Sha256};
use sqlx::mysql::MySqlPool;

use crate::config::TEAM_ID;
use crate::report::load::load_dataset;
use crate::server::DIST;
use crate::{api, sync};

pub async fn export(pool: &MySqlPool, to: &Path) -> Result<()> {
    let data = load_dataset(pool, TEAM_ID).await?;
    let snapshot = snapshot_json(&api::documents(&data)?, sync::checked_at(pool).await?)?;
    let index = std::fs::read_to_string(format!("{DIST}/index.html"))
        .with_context(|| format!("reading {DIST}/index.html; run `npm run build` first"))?;
    let html = inline_assets(&index, &snapshot, |path| {
        std::fs::read_to_string(format!("{DIST}{path}"))
            .with_context(|| format!("reading {DIST}{path}"))
    })?;
    std::fs::write(to, html).with_context(|| format!("writing {}", to.display()))
}

/// `{"checkedAt": …, "documents": {path: document, …}}`, safe inside a
/// `<script>` element: `<` only occurs inside JSON strings, where `<`
/// means the same, so no `</script>` or `<!--` can end or derail the element.
fn snapshot_json(documents: &[(String, Vec<u8>)], checked_at: Option<String>) -> Result<String> {
    let mut json = format!(
        "{{\"checkedAt\":{},\"documents\":{{",
        serde_json::to_string(&checked_at)?
    );
    for (i, (path, document)) in documents.iter().enumerate() {
        if i > 0 {
            json.push(',');
        }
        json.push_str(&serde_json::to_string(path)?);
        json.push(':');
        json.push_str(std::str::from_utf8(document)?);
    }
    json.push_str("}}");
    Ok(json.replace('<', "\\u003c"))
}

/// A file directly under `/assets/`, as Vite names them.
fn is_safe_asset_path(path: &str) -> bool {
    let Some(name) = path.strip_prefix("/assets/") else {
        return false;
    };
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphanumeric() || first == b'_' || first == b'-')
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Replaces `</script` (in any ASCII case) with `<\/script` (preserving case).
fn escape_closing_script(code: &str) -> String {
    let mut out = String::with_capacity(code.len());
    let mut rest = code;
    while rest.len() >= 8 {
        if rest.as_bytes()[..8].eq_ignore_ascii_case(b"</script") {
            out.push_str("<\\/");
            out.push_str(&rest[2..8]);
            rest = &rest[8..];
        } else {
            let step = rest.chars().next().map_or(1, char::len_utf8);
            out.push_str(&rest[..step]);
            rest = &rest[step..];
        }
    }
    out.push_str(rest);
    out
}

fn contains_closing_style(css: &str) -> bool {
    css.as_bytes()
        .windows(7)
        .any(|w| w.eq_ignore_ascii_case(b"</style"))
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(b2 & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn sha256_source(text: &str) -> String {
    format!(
        "'sha256-{}'",
        base64_encode(&Sha256::digest(text.as_bytes()))
    )
}

/// Replaces every element of the built index.html that loads a file from
/// `/assets/` with the file's content, and puts the snapshot ahead of the
/// first one so the page's script finds it. `read` takes the path as written
/// in the page, such as "/assets/index-CH1jHogz.js".
fn inline_assets(
    index: &str,
    snapshot: &str,
    mut read: impl FnMut(&str) -> Result<String>,
) -> Result<String> {
    const MARKER: &str = "\"/assets/";
    let mut html = String::with_capacity(index.len() + snapshot.len());
    let mut rest = index;
    let mut scripts = 0;
    let mut placed = false;
    let mut script_hashes = Vec::new();
    while let Some(found) = rest.find(MARKER) {
        let start = rest[..found]
            .rfind('<')
            .ok_or_else(|| anyhow!("index.html: /assets/ outside a tag"))?;
        let path_start = found + 1;
        let path_len = rest[path_start..]
            .find('"')
            .ok_or_else(|| anyhow!("index.html: unclosed attribute"))?;
        let path = &rest[path_start..path_start + path_len];
        if !is_safe_asset_path(path) {
            bail!("index.html: unexpected asset path {path:?}");
        }
        let tag = &rest[start..];
        let content = read(path)?;
        html.push_str(&rest[..start]);
        if !placed {
            let boot = format!("window.__KNICKS__={snapshot}");
            script_hashes.push(sha256_source(&boot));
            html.push_str(&format!("<script>{boot}</script>\n"));
            placed = true;
        }
        let end = if tag.starts_with("<script") {
            scripts += 1;
            // "</script" inside the code, in any case, would end the element
            // early; "<\/" means the same to JavaScript in a string or a
            // regular expression.
            let safe = escape_closing_script(&content);
            script_hashes.push(sha256_source(&safe));
            html.push_str(&format!("<script type=\"module\">{safe}</script>"));
            tag.find("</script>")
                .map(|i| i + "</script>".len())
                .ok_or_else(|| anyhow!("index.html: unclosed <script>"))?
        } else if tag.starts_with("<link") {
            if contains_closing_style(&content) {
                bail!("{path} contains </style and can't be inlined");
            }
            html.push_str(&format!("<style>{content}</style>"));
            tag.find('>')
                .map(|i| i + 1)
                .ok_or_else(|| anyhow!("index.html: unclosed <link>"))?
        } else {
            bail!("index.html loads {path} in a way export doesn't know");
        };
        rest = &rest[start + end..];
    }
    if scripts == 0 {
        bail!("index.html loads no script from /assets/; run `npm run build` first");
    }
    html.push_str(rest);
    let csp = format!(
        "default-src 'none'; script-src {}; style-src 'unsafe-inline'; img-src data:; base-uri 'none'; form-action 'none'",
        script_hashes.join(" ")
    );
    if let Some(head) = html.find("<head>") {
        let insert_at = head + "<head>".len();
        html.insert_str(
            insert_at,
            &format!("<meta http-equiv=\"Content-Security-Policy\" content=\"{csp}\" />"),
        );
    }
    Ok(html)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_cannot_close_its_script_element() {
        let documents = vec![(
            "/api/report".to_string(),
            br#"{"name":"</script><b>"}"#.to_vec(),
        )];
        let json = snapshot_json(&documents, Some("2026-11-14T00:00:00Z".into())).unwrap();
        assert!(!json.contains('<'));
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["checkedAt"], "2026-11-14T00:00:00Z");
        assert_eq!(parsed["documents"]["/api/report"]["name"], "</script><b>");
    }

    #[test]
    fn inlines_the_script_and_stylesheet_after_the_snapshot() {
        let index = "<head><title>T</title>\n  <script type=\"module\" crossorigin src=\"/assets/a.js\"></script>\n  <link rel=\"stylesheet\" crossorigin href=\"/assets/a.css\">\n</head><body></body>";
        let html = inline_assets(index, "{}", |path| {
            Ok(match path {
                "/assets/a.js" => "let s = \"</script>\";".to_string(),
                "/assets/a.css" => "body{}".to_string(),
                other => panic!("unexpected {other}"),
            })
        })
        .unwrap();
        let csp = format!(
            "default-src 'none'; script-src {} {}; style-src 'unsafe-inline'; img-src data:; base-uri 'none'; form-action 'none'",
            sha256_source("window.__KNICKS__={}"),
            sha256_source("let s = \"<\\/script>\";")
        );
        assert_eq!(
            html,
            format!(
                "<head><meta http-equiv=\"Content-Security-Policy\" content=\"{csp}\" /><title>T</title>\n  <script>window.__KNICKS__={{}}</script>\n<script type=\"module\">let s = \"<\\/script>\";</script>\n  <style>body{{}}</style>\n</head><body></body>"
            )
        );
        assert!(inline_assets("<body></body>", "{}", |_| Ok(String::new())).is_err());
    }

    #[test]
    fn inlined_code_cannot_close_its_element_whatever_the_case() {
        let index = "<head><script type=\"module\" src=\"/assets/a.js\"></script><link rel=\"stylesheet\" href=\"/assets/a.css\"></head>";
        let html = inline_assets(index, "{}", |path| {
            Ok(if path.ends_with(".js") {
                r#"a("</SCRIPT>", "</Script >")"#.to_string()
            } else {
                "b{}".to_string()
            })
        })
        .unwrap();
        assert!(html.contains(r#"a("<\/SCRIPT>", "<\/Script >")"#));
        let err = inline_assets(index, "{}", |path| {
            Ok(if path.ends_with(".js") {
                "x".to_string()
            } else {
                "a{}</STYLE>".to_string()
            })
        })
        .unwrap_err();
        assert!(err.to_string().contains("</style"));
    }

    #[test]
    fn inlines_only_files_named_directly_under_assets() {
        let index = "<head><script type=\"module\" src=\"/assets/../../.env\"></script></head>";
        let mut read = Vec::new();
        let err = inline_assets(index, "{}", |path| {
            read.push(path.to_string());
            Ok("x".to_string())
        })
        .unwrap_err();
        assert!(err.to_string().contains("asset path"));
        assert!(read.is_empty());
    }
}
