//! The approval page an outside agent's browser lands on (`/connect-agent`): the person enters
//! a pairing code from this environment and picks an access level. Self-contained, no framework.

use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{Html, IntoResponse, Response};

/// Headers every page of this flow carries.
pub(super) fn page_headers(headers: &mut HeaderMap) {
    for (name, value) in [
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'",
        ),
        (header::X_FRAME_OPTIONS, "DENY"),
        (header::CACHE_CONTROL, "no-store"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

const STYLE: &str = "body{font:16px system-ui,sans-serif;max-width:32rem;margin:4rem auto;padding:0 1rem;color:#222}\
input,select,button{font:inherit;padding:.5rem;margin:.25rem 0;width:100%;box-sizing:border-box}\
button{cursor:pointer}.err{color:#b00020}small{color:#666}";

pub(super) fn error_page(description: &str) -> String {
    format!(
        "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\"><title>T3 Code sign-in</title>\n<style>{STYLE}</style></head>\n<body><h1>Sign-in problem</h1><p>{}</p></body></html>",
        escape(description)
    )
}

const APPROVAL: &str = r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>Connect an agent to T3 Code</title>
<style>__STYLE__</style></head>
<body><h1>Connect an agent</h1>
<p id="who">Checking the request…</p>
<form id="form" hidden>
  <label>Pairing code from this environment<br><input id="code" autocomplete="off" required></label>
  <label>Access<br><select id="access">
    <option value="read-only">Read only</option>
    <option value="approval-required" selected>Approval required</option>
    <option value="auto-accept-edits">Auto-accept edits</option>
    <option value="auto">Auto</option>
    <option value="full-access">Full access</option></select></label>
  <button type="submit">Approve</button>
  <button type="button" id="deny">Deny</button>
  <p id="error" class="err"></p>
  <small>Mint a code with <code>kiln-server auth pairing create</code>.</small>
</form>
<script>
const authorization = Object.fromEntries(new URLSearchParams(location.search));
const post = (path, body) => fetch(path, {method: "POST", headers: {"content-type": "application/json"}, body: JSON.stringify(body)});
(async () => {
  const response = await post("/oauth/mcp/approval", authorization);
  const body = await response.json().catch(() => ({}));
  if (body.redirectTo) return location.assign(body.redirectTo);
  if (!response.ok) { document.getElementById("who").textContent = body.message || "This sign-in link is not valid."; return; }
  document.getElementById("who").textContent = body.clientName + " (" + body.redirectHost + ") wants to use T3 Code on " + body.environmentHost + ".";
  document.getElementById("form").hidden = false;
})();
const decide = async (decision) => {
  const response = await post("/oauth/mcp/decision", {authorization, decision});
  const body = await response.json().catch(() => ({}));
  if (body.redirectTo) return location.assign(body.redirectTo);
  document.getElementById("error").textContent = body.message || "That did not work.";
};
document.getElementById("form").addEventListener("submit", (event) => {
  event.preventDefault();
  decide({_tag: "pairing-code", access: document.getElementById("access").value, code: document.getElementById("code").value});
});
document.getElementById("deny").addEventListener("click", () => decide({_tag: "deny"}));
</script></body></html>
"#;

/// `GET /connect-agent`.
pub(super) async fn approval_page() -> Response {
    let mut response = Html(APPROVAL.replace("__STYLE__", STYLE)).into_response();
    page_headers(response.headers_mut());
    response
}
