use crate::metrics::MetricsLedger;
use anyhow::Result;
use std::net::SocketAddr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Render a single HTTP response for the loopback dashboard (also testable without a live socket).
pub fn build_http_response(request_line: &str, ledger: &MetricsLedger) -> (u16, &'static str, String) {
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("/");

    if method != "GET" {
        return (405, "text/plain; charset=utf-8", "Method Not Allowed".to_string());
    }

    match path {
        "/" | "/index.html" => (200, "text/html; charset=utf-8", DASHBOARD_HTML.to_string()),
        "/api/metrics" => match ledger.summarize(None) {
            Ok(summary) => {
                let body = serde_json::to_string_pretty(&summary).unwrap_or_else(|_| "{}".to_string());
                (200, "application/json; charset=utf-8", body)
            }
            Err(e) => (
                500,
                "application/json; charset=utf-8",
                serde_json::json!({ "error": e.to_string() }).to_string(),
            ),
        },
        _ => (404, "text/plain; charset=utf-8", "Not Found".to_string()),
    }
}

/// Start a strict `127.0.0.1` loopback HTTP server for inspecting local `metrics.jsonl`.
pub async fn serve_dashboard(port: u16, ledger: MetricsLedger, open_browser: bool) -> Result<()> {
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let listener = TcpListener::bind(addr).await?;
    let actual_port = listener.local_addr()?.port();
    let url = format!("http://127.0.0.1:{}/", actual_port);

    println!("ANTIGRAVITY CORE Local Dashboard listening on {}", url);
    println!("  Ledger: {}", ledger.path().display());
    println!("  Press Ctrl+C to stop (strictly loopback 127.0.0.1, zero external telemetry).");

    if open_browser {
        open_local_url(&url);
    }

    loop {
        let (stream, _) = listener.accept().await?;
        let ledger_c = ledger.clone();
        tokio::spawn(async move {
            let _ = handle_connection(stream, &ledger_c).await;
        });
    }
}

async fn handle_connection(mut stream: TcpStream, ledger: &MetricsLedger) -> Result<()> {
    let mut buf = [0u8; 4096];
    let n = stream.read(&mut buf).await?;
    if n == 0 {
        return Ok(());
    }
    let req = String::from_utf8_lossy(&buf[..n]);
    let first_line = req.lines().next().unwrap_or("");
    let (status, content_type, body) = build_http_response(first_line, ledger);
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Internal Server Error",
    };

    let resp = format!(
        "HTTP/1.1 {} {}\r\n\
         Content-Type: {}\r\n\
         Content-Length: {}\r\n\
         X-Frame-Options: DENY\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Cache-Control: no-store\r\n\
         Content-Security-Policy: default-src 'self' 'unsafe-inline'\r\n\
         Connection: close\r\n\r\n{}",
        status,
        reason,
        content_type,
        body.len(),
        body
    );
    stream.write_all(resp.as_bytes()).await?;
    stream.shutdown().await?;
    Ok(())
}

fn open_local_url(url: &str) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/c", "start", "", url])
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

const DASHBOARD_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<title>ANTIGRAVITY CORE — Local Metrics</title>
<style>
  :root { --bg:#0b0f17; --card:#131a26; --border:#243044; --fg:#e6edf7; --muted:#8fa1bc; --accent:#38bdf8; --ok:#22c55e; }
  * { box-sizing: border-box; }
  body { margin:0; font-family: system-ui, -apple-system, Segoe UI, Roboto, sans-serif; background:var(--bg); color:var(--fg); padding:28px; }
  .wrap { max-width:980px; margin:0 auto; }
  header { display:flex; align-items:center; justify-content:space-between; margin-bottom:24px; }
  h1 { margin:0; font-size:20px; letter-spacing:0.4px; }
  .badge { font-size:12px; color:var(--ok); border:1px solid #1e4631; background:#0f261b; padding:4px 10px; border-radius:999px; }
  button { background:#1c2738; color:var(--fg); border:1px solid var(--border); padding:7px 14px; border-radius:8px; cursor:pointer; font-size:13px; }
  button:hover { border-color:var(--accent); }
  .grid { display:grid; grid-template-columns:repeat(auto-fit,minmax(190px,1fr)); gap:14px; margin-bottom:24px; }
  .card { background:var(--card); border:1px solid var(--border); border-radius:12px; padding:16px; }
  .label { color:var(--muted); font-size:12px; text-transform:uppercase; letter-spacing:0.6px; }
  .val { font-size:26px; font-weight:700; margin-top:6px; color:var(--fg); }
  .sub { color:var(--muted); font-size:12px; margin-top:4px; }
  table { width:100%; border-collapse:collapse; background:var(--card); border:1px solid var(--border); border-radius:12px; overflow:hidden; }
  th, td { padding:11px 14px; text-align:left; border-bottom:1px solid var(--border); font-size:13px; }
  th { color:var(--muted); font-weight:600; background:#0f1520; }
  tr:last-child td { border-bottom:none; }
  code { color:var(--accent); }
</style>
</head>
<body>
<div class="wrap">
  <header>
    <div>
      <h1>ANTIGRAVITY CORE — Local Telemetry</h1>
      <div class="sub">100% local loopback (127.0.0.1) · zero outbound telemetry · zero file contents stored</div>
    </div>
    <div style="display:flex;gap:10px;align-items:center;">
      <span class="badge">Local Only</span>
      <button onclick="load()">Refresh</button>
    </div>
  </header>

  <div class="grid">
    <div class="card"><div class="label">MCP Calls</div><div class="val" id="calls">-</div><div class="sub" id="ops">-</div></div>
    <div class="card"><div class="label">Cache Hit Rate</div><div class="val" id="cache">-</div><div class="sub" id="cacheSub">-</div></div>
    <div class="card"><div class="label">Inline Bytes Saved</div><div class="val" id="saved">-</div><div class="sub" id="bytesSub">-</div></div>
    <div class="card"><div class="label">Total Tool Time</div><div class="val" id="dur">-</div><div class="sub" id="spills">-</div></div>
  </div>

  <table>
    <thead>
      <tr><th>Tool</th><th>Calls</th><th>Logical Ops</th><th>Duration (ms)</th><th>Raw Bytes</th><th>Returned Bytes</th><th>Spills</th><th>Errors</th></tr>
    </thead>
    <tbody id="rows"><tr><td colspan="8" style="color:var(--muted)">Loading...</td></tr></tbody>
  </table>
</div>
<script>
function fmtB(n){ if(n>=1048576) return (n/1048576).toFixed(2)+' MB'; if(n>=1024) return (n/1024).toFixed(1)+' KB'; return n+' B'; }
async function load(){
  const r = await fetch('/api/metrics');
  const d = await r.json();
  document.getElementById('calls').textContent = d.total_calls;
  document.getElementById('ops').textContent = `${d.total_logical_ops} ops (${d.avg_ops_per_call.toFixed(2)} ops/call)`;
  document.getElementById('cache').textContent = d.cache_hit_rate_pct.toFixed(1)+'%';
  document.getElementById('cacheSub').textContent = `${d.cache_hits} hits / ${d.cache_misses} misses`;
  document.getElementById('saved').textContent = fmtB(d.bytes_saved_inline);
  document.getElementById('bytesSub').textContent = `raw ${fmtB(d.total_raw_bytes)} -> inline ${fmtB(d.total_returned_bytes)}`;
  document.getElementById('dur').textContent = d.total_duration_ms+' ms';
  document.getElementById('spills').textContent = `${d.spills} spill files`;
  const tbody = document.getElementById('rows');
  const entries = Object.entries(d.by_tool || {});
  if(!entries.length){ tbody.innerHTML = '<tr><td colspan="8" style="color:var(--muted)">No MCP calls recorded yet.</td></tr>'; return; }
  tbody.innerHTML = entries.map(([k,v]) =>
    `<tr><td><code>${k}</code></td><td>${v.calls}</td><td>${v.logical_ops}</td><td>${v.total_duration_ms}</td><td>${fmtB(v.total_raw_bytes)}</td><td>${fmtB(v.total_returned_bytes)}</td><td>${v.spills}</td><td>${v.errors}</td></tr>`
  ).join('');
}
load();
setInterval(load, 5000);
</script>
</body>
</html>
"#;
