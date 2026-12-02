// The browser page a loopback sign-in ends on: `packages/ai/src/utils/oauth-page.ts`.
//
// The page is the only thing a browser shows for a finished login, so it is part of the flow's
// behaviour and the oracle records its exact bytes. `oauth-page.ts` lives under `utils/` in the
// original but its only consumer is the callback server, so it is ported here; the MCP extension's
// own page (`extensions/mcp/oauth.ts` in the coding agent) should call these two functions once its
// slice lands rather than keep a second copy of the template.
//
// The page escapes its four inputs and nothing else: the markup, the CSS and the inline logo are
// copied from the original byte for byte.

/// `oauthSuccessHtml`: the page that says the sign-in worked.
#[must_use]
pub fn oauth_success_html(message: &str) -> String {
    render_page(
        "Authentication successful",
        "Authentication successful",
        message,
        None,
    )
}

/// `oauthErrorHtml`: the page that says the sign-in failed, with an optional detail block.
#[must_use]
pub fn oauth_error_html(message: &str, details: Option<&str>) -> String {
    render_page(
        "Authentication failed",
        "Authentication failed",
        message,
        details,
    )
}

/// The inline logo, as the original embeds it.
const LOGO_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 800 800" aria-hidden="true"><path fill="#F09082" d="M165.29 165.29H517.36V400H400V282.65H165.29Z"/><path fill="#4D9ABF" d="M165.29 282.65H282.65V400H400V517.36H282.65V634.72H165.29Z"/><path fill="#F1BE58" d="M517.36 400H634.72V634.72H517.36Z"/></svg>"##;

/// `escapeHtml`: the five replacements, in the original's order.
fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// `renderPage`: one template with the title, heading, message and optional details.
fn render_page(title: &str, heading: &str, message: &str, details: Option<&str>) -> String {
    let title = escape_html(title);
    let heading = escape_html(heading);
    let message = escape_html(message);
    let details = details.map(escape_html);
    let details_block = match &details {
        Some(details) => format!("<div class=\"details\">{details}</div>"),
        None => String::new(),
    };
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>{title}</title>
  <style>
    :root {{
      --text: #fafafa;
      --text-dim: #a1a1aa;
      --page-bg: #09090b;
      --font-sans: ui-sans-serif, system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, "Helvetica Neue", Arial, "Noto Sans", sans-serif, "Apple Color Emoji", "Segoe UI Emoji", "Segoe UI Symbol", "Noto Color Emoji";
      --font-mono: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, "Liberation Mono", "Courier New", monospace;
    }}
    * {{ box-sizing: border-box; }}
    html {{ color-scheme: dark; }}
    body {{
      margin: 0;
      min-height: 100vh;
      display: flex;
      align-items: center;
      justify-content: center;
      padding: 24px;
      background: var(--page-bg);
      color: var(--text);
      font-family: var(--font-sans);
      text-align: center;
    }}
    main {{
      width: 100%;
      max-width: 560px;
      display: flex;
      flex-direction: column;
      align-items: center;
      justify-content: center;
    }}
    .logo {{
      width: 72px;
      height: 72px;
      display: block;
      margin-bottom: 24px;
    }}
    h1 {{
      margin: 0 0 10px;
      font-size: 28px;
      line-height: 1.15;
      font-weight: 650;
      color: var(--text);
    }}
    p {{
      margin: 0;
      line-height: 1.7;
      color: var(--text-dim);
      font-size: 15px;
    }}
    .details {{
      margin-top: 16px;
      font-family: var(--font-mono);
      font-size: 13px;
      color: var(--text-dim);
      white-space: pre-wrap;
      word-break: break-word;
    }}
  </style>
</head>
<body>
  <main>
    <div class="logo">{LOGO_SVG}</div>
    <h1>{heading}</h1>
    <p>{message}</p>
    {details_block}
  </main>
</body>
</html>"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_escapes_its_inputs_and_keeps_the_template() {
        let page = oauth_error_html("failed <here>", Some("a & b"));
        assert!(page.contains("<h1>Authentication failed</h1>"));
        assert!(page.contains("<p>failed &lt;here&gt;</p>"));
        assert!(page.contains("<div class=\"details\">a &amp; b</div>"));
        assert!(page.contains("fill=\"#F09082\""));
    }

    #[test]
    fn a_success_page_has_no_details_block() {
        let page = oauth_success_html("Signed in to Example.");
        assert!(page.contains("<title>Authentication successful</title>"));
        assert!(!page.contains("class=\"details\""));
    }
}
