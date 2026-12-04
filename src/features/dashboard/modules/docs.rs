//! Module documentation routing, markdown/block rendering, and document URL linking.

use crate::config::ConfigStore;
use crate::gateway::modules::ModuleDescriptor;
use crate::http::write_error;
use std::io::{self, Write};
use std::net::TcpStream;
use std::path::Path;

fn extract_query_param(path: &str, key: &str) -> Option<String> {
    let (_, query) = path.split_once('?')?;
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key && !v.trim().is_empty() {
            return Some(v.trim().to_string());
        }
    }
    None
}

/// Extracts a module ID from paths like `/modules/{id}/doc` or `/modules/{id}/docs`.
pub fn extract_module_id_from_doc_path(path: &str) -> Option<String> {
    if let Some(id) = extract_query_param(path, "id") {
        return Some(id);
    }
    let clean = path.split('?').next().unwrap_or(path).trim_matches('/');
    let parts: Vec<&str> = clean.split('/').collect();
    if parts.len() >= 3 && parts[0] == "modules" {
        let sub = parts[2];
        if sub == "doc" || sub == "docs" || sub == "documentation" || sub == "doc.html" {
            return Some(parts[1].to_string());
        }
    }
    None
}

fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for c in input.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// Simple safe converter for markdown subsets (headers, lists, code blocks, bold, links).
fn render_markdown_to_safe_html(markdown: &str) -> String {
    let mut html = String::with_capacity(markdown.len() * 2);
    let mut in_code_block = false;

    for line in markdown.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            if in_code_block {
                html.push_str("</code></pre>\n");
                in_code_block = false;
            } else {
                html.push_str("<pre class=\"code-block\"><code>");
                in_code_block = true;
            }
            continue;
        }

        if in_code_block {
            html.push_str(&escape_html(line));
            html.push('\n');
            continue;
        }

        if let Some(rest) = line.strip_prefix("### ") {
            html.push_str("<h3>");
            html.push_str(&escape_html(rest.trim()));
            html.push_str("</h3>\n");
        } else if let Some(rest) = line.strip_prefix("## ") {
            html.push_str("<h2>");
            html.push_str(&escape_html(rest.trim()));
            html.push_str("</h2>\n");
        } else if let Some(rest) = line.strip_prefix("# ") {
            html.push_str("<h1>");
            html.push_str(&escape_html(rest.trim()));
            html.push_str("</h1>\n");
        } else if let Some(rest) = line.strip_prefix("- ") {
            html.push_str("<li>");
            html.push_str(&render_inline_markup(rest.trim()));
            html.push_str("</li>\n");
        } else if trimmed.is_empty() {
            html.push_str("<div class=\"spacer\"></div>\n");
        } else {
            html.push_str("<p>");
            html.push_str(&render_inline_markup(line));
            html.push_str("</p>\n");
        }
    }

    if in_code_block {
        html.push_str("</code></pre>\n");
    }
    html
}

fn render_inline_markup(text: &str) -> String {
    let escaped = escape_html(text);
    // Replace `code` with <code>code</code>
    let mut out = String::new();
    let parts = escaped.split('`');
    let mut is_code = false;
    for part in parts {
        if is_code {
            out.push_str("<code>");
            out.push_str(part);
            out.push_str("</code>");
        } else {
            out.push_str(part);
        }
        is_code = !is_code;
    }
    out
}

fn read_local_doc_file(module_id: &str, relative_path: &str) -> Option<String> {
    if relative_path.contains("..") {
        return None;
    }
    let state_dir = crate::gateway::installer::get_state_dir();
    let candidates = [
        state_dir
            .join("modules")
            .join(module_id)
            .join(relative_path),
        Path::new("addons").join(module_id).join(relative_path),
        Path::new(relative_path).to_path_buf(),
    ];
    for cand in &candidates {
        if cand.is_file() {
            if let Ok(content) = std::fs::read_to_string(cand) {
                return Some(content);
            }
        }
    }
    None
}

/// Renders HTML document viewer page for a module.
pub fn handle_module_doc_page(
    client: &mut TcpStream,
    request_path: &str,
    store: &ConfigStore,
) -> io::Result<()> {
    let Some(raw_id) = extract_module_id_from_doc_path(request_path) else {
        return write_error(
            client,
            400,
            "Bad Request",
            "Missing module identifier in path",
        );
    };

    let reg = store.module_registry();
    let guard = match reg.read() {
        Ok(g) => g,
        Err(e) => return write_error(client, 500, "Internal Error", &e.to_string()),
    };

    let resolved_id = guard.resolve_module_id(&raw_id).unwrap_or(raw_id);
    let Some(desc) = guard.get_module(&resolved_id).cloned() else {
        return write_error(
            client,
            404,
            "Not Found",
            &format!("Module '{resolved_id}' not found"),
        );
    };
    drop(guard);

    // If an external doc URL is set and no custom doc_content block was provided, redirect directly
    let has_doc_content = desc
        .doc_content
        .as_ref()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    if !has_doc_content {
        if let Some(ref url) = desc.doc_url {
            let trimmed = url.trim();
            if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                let redirect = format!(
                    "HTTP/1.1 302 Found\r\nLocation: {trimmed}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                client.write_all(redirect.as_bytes())?;
                return client.flush();
            }
        }
    }

    let rendered_html = generate_doc_page_html(&desc);
    write!(
        client,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-cache, no-store, must-revalidate\r\nAccess-Control-Allow-Origin: *\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        rendered_html.len(),
        rendered_html
    )?;
    client.flush()
}

/// JSON endpoint returning documentation metadata for agents and dashboard APIs.
pub fn handle_get_module_doc(
    client: &mut TcpStream,
    request_path: &str,
    store: &ConfigStore,
) -> io::Result<()> {
    let Some(raw_id) = extract_module_id_from_doc_path(request_path) else {
        return write_error(
            client,
            400,
            "Bad Request",
            "Missing module identifier in path",
        );
    };

    let reg = store.module_registry();
    let guard = match reg.read() {
        Ok(g) => g,
        Err(e) => return write_error(client, 500, "Internal Error", &e.to_string()),
    };

    let resolved_id = guard.resolve_module_id(&raw_id).unwrap_or(raw_id);
    let Some(desc) = guard.get_module(&resolved_id).cloned() else {
        return write_error(
            client,
            404,
            "Not Found",
            &format!("Module '{resolved_id}' not found"),
        );
    };
    drop(guard);

    let doc_url = desc
        .doc_url
        .clone()
        .unwrap_or_else(|| format!("/modules/{}/doc", desc.id));
    let resp = serde_json::json!({
        "ok": true,
        "status": "ok",
        "id": desc.id,
        "name": desc.name,
        "namespace": desc.namespace,
        "kind": desc.kind,
        "version": desc.version,
        "doc_url": doc_url,
        "doc_content": desc.doc_content,
        "capabilities": desc.capabilities,
        "source": desc.source,
    });
    let bytes = serde_json::to_vec(&resp).unwrap_or_default();
    write!(
        client,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    )?;
    client.write_all(&bytes)?;
    client.flush()
}

fn generate_doc_page_html(desc: &ModuleDescriptor) -> String {
    let icon = escape_html(desc.icon.as_deref().unwrap_or("◫"));
    let name = escape_html(&desc.name);
    let id = escape_html(&desc.id);
    let ns = escape_html(&desc.namespace);
    let ver = desc.version.as_deref().unwrap_or("1.0.0");
    let doc_url_val = desc
        .doc_url
        .clone()
        .unwrap_or_else(|| format!("/modules/{id}/doc"));

    let ext_link_btn = if doc_url_val.starts_with("http://") || doc_url_val.starts_with("https://")
    {
        format!(
            "<a href=\"{}\" class=\"btn-secondary\" target=\"_blank\" rel=\"noopener noreferrer\">Official external docs</a>",
            escape_html(&doc_url_val)
        )
    } else {
        String::new()
    };

    let content_body = if let Some(ref text) = desc.doc_content {
        render_markdown_to_safe_html(text)
    } else if let Some(local_text) = read_local_doc_file(&desc.id, "README.md") {
        render_markdown_to_safe_html(&local_text)
    } else {
        format!(
            "<div class=\"empty-docs\">
              <h3>No documentation configured yet</h3>
              <p>Module <code>{id}</code> does not have an inline document block yet.</p>
              <p>Add a documentation block or link an external reference URL from module configuration.</p>
              <div class=\"action-row\">
                <a href=\"/modules/{id}/config\" class=\"btn-solid\">Open module configuration</a>
              </div>
            </div>"
        )
    };

    let caps_html = desc
        .capabilities
        .iter()
        .map(|c| {
            format!(
                "<span class=\"badge badge-accent\">{}</span>",
                escape_html(c)
            )
        })
        .collect::<Vec<_>>()
        .join(" ");

    format!(
        r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<meta name="color-scheme" content="light dark">
<title>{name} Documentation — Toolcase Gateway</title>
<link rel="icon" type="image/svg+xml" href="/gateway-ui/favicon.svg">
<link rel="stylesheet" href="/gateway-ui/tokens.css?v=1">
<link rel="stylesheet" href="/gateway-ui/studio.css?v=2">
<script defer src="/gateway-ui/auth.js?v=2"></script>
<script defer src="/gateway-ui/studio.js?v=2"></script>
<style>
  .meta-bar {{ display: flex; gap: var(--sp-8); align-items: center; flex-wrap: wrap; margin-top: var(--sp-12); }}
  .doc-actions {{ display: flex; gap: var(--sp-8); flex-wrap: wrap; align-items: center; }}
  .action-row {{ margin-top: var(--sp-16); display: flex; justify-content: center; }}
</style>
</head>
<body>
<a class="ui-skip-link" href="#main-content">Skip to documentation</a>

<header class="topbar">
  <div class="brand-group">
    <a href="/dashboard" class="brand-logo" aria-label="Toolcase Gateway">
      <span class="brand-mark" aria-hidden="true">
        <svg class="ui-ico" viewBox="0 0 24 24">
          <rect x="3" y="3" width="7" height="7" rx="1.5"></rect>
          <rect x="14" y="3" width="7" height="7" rx="1.5"></rect>
          <rect x="3" y="14" width="7" height="7" rx="1.5"></rect>
          <rect x="14" y="14" width="7" height="7" rx="1.5"></rect>
        </svg>
      </span>
      <span>Toolcase Gateway</span>
    </a>
    <nav class="breadcrumb" aria-label="Breadcrumb">
      <span class="breadcrumb-sep">/</span>
      <a href="/dashboard">Gateway Console</a>
      <span class="breadcrumb-sep">/</span>
      <a href="/dashboard#modules-section">Modules</a>
      <span class="breadcrumb-sep">/</span>
      <span class="breadcrumb-current">{name}</span>
    </nav>
  </div>
  <nav class="studio-nav" aria-label="Documentation navigation">
    <a href="/dashboard">Gateway Console</a>
    <a href="/modules/{id}/config">Configure</a>
    <span id="ui-auth-user" class="auth-user-pill u-hidden"></span>
    <button type="button" class="auth-logout-btn u-hidden" id="ui-logout-btn">Sign out</button>
    <button type="button" class="theme-btn" id="theme-toggle" aria-label="Switch color theme">Dark</button>
  </nav>
</header>

<main class="wrap wrap-narrow" id="main-content" tabindex="-1">
  <div class="header-box">
    <div class="header-box-row">
      <div>
        <h1 class="ui-hero-title"><span>{icon}</span> {name}</h1>
        <div class="meta-bar">
          <span class="badge badge-idle tabular-nums">v{ver}</span>
          <code>{ns}</code>
          {caps_html}
        </div>
      </div>
      <div class="doc-actions">
        {ext_link_btn}
        <a href="/modules/{id}/config" class="btn-secondary">Module settings</a>
      </div>
    </div>
  </div>

  <article class="card doc-prose ui-reveal">
    {content_body}
  </article>

  <footer class="studio-footer">
    <span>Toolcase Gateway · Module Documentation</span>
    <div>
      <a href="/modules/{id}/config">Module Settings</a> · <a href="/dashboard">Overview</a>
    </div>
  </footer>
</main>
</body>
</html>"##
    )
}
