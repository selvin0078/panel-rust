use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

const SERVER_DIR: &str = r"C:\Users\14-EP0027LA\Downloads\Server de pruebas";
const PORT: u16 = 8090;

struct ServerState {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    logs: VecDeque<String>,
    ram_gb: u32,
}

impl ServerState {
    fn new() -> Self {
        Self {
            child: None,
            stdin: None,
            logs: VecDeque::with_capacity(600),
            ram_gb: 4,
        }
    }

    fn push_log(&mut self, line: String) {
        if self.logs.len() >= 600 {
            self.logs.pop_front();
        }
        self.logs.push_back(line);
    }

    fn is_running(&mut self) -> bool {
        let mut exit_msg = None;
        if let Some(ref mut c) = self.child {
            match c.try_wait() {
                Ok(Some(status)) => {
                    exit_msg = Some(format!("[PANEL] Servidor detenido ({status})"));
                }
                Ok(None) => return true,
                Err(_) => return false,
            }
        }
        if let Some(msg) = exit_msg {
            self.push_log(msg);
            self.child = None;
            self.stdin = None;
        }
        false
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn url_decode(s: &str) -> String {
    let mut bytes = Vec::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(hex) = std::str::from_utf8(&b[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    bytes.push(v);
                    i += 3;
                    continue;
                }
            }
        } else if b[i] == b'+' {
            bytes.push(b' ');
            i += 1;
            continue;
        }
        bytes.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&bytes).to_string()
}

fn safe_path(rel: &str) -> Option<PathBuf> {
    let base = Path::new(SERVER_DIR);
    let mut p = PathBuf::from(base);
    let clean = rel.replace('\\', "/");
    for comp in Path::new(&clean).components() {
        match comp {
            Component::Normal(seg) => p.push(seg),
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(p)
}

fn start_server(state: &Arc<Mutex<ServerState>>) -> Result<(), String> {
    let mut st = state.lock().unwrap();
    if st.is_running() {
        return Err("El servidor ya esta encendido.".into());
    }
    let ram = st.ram_gb;
    let mut cmd = Command::new("java");
    cmd.current_dir(SERVER_DIR)
        .arg(format!("-Xms1G"))
        .arg(format!("-Xmx{}G", ram))
        .arg("-jar")
        .arg("purpur.jar")
        .arg("nogui")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| format!("Error iniciando java: {e}"))?;
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    st.logs.clear();
    st.push_log(format!("[PANEL] Iniciando purpur.jar (-Xmx{}G)...", ram));
    st.child = Some(child);
    st.stdin = stdin;

    if let Some(out) = stdout {
        let s_clone = Arc::clone(state);
        thread::spawn(move || {
            let reader = BufReader::new(out);
            for line in reader.lines().map_while(Result::ok) {
                s_clone.lock().unwrap().push_log(line);
            }
        });
    }
    if let Some(err) = stderr {
        let s_clone = Arc::clone(state);
        thread::spawn(move || {
            let reader = BufReader::new(err);
            for line in reader.lines().map_while(Result::ok) {
                s_clone.lock().unwrap().push_log(format!("[ERR] {line}"));
            }
        });
    }
    Ok(())
}

fn send_cmd(state: &Arc<Mutex<ServerState>>, command: &str) -> Result<(), String> {
    let mut st = state.lock().unwrap();
    if !st.is_running() {
        return Err("El servidor esta apagado.".into());
    }
    let write_res = if let Some(ref mut sin) = st.stdin {
        writeln!(sin, "{command}").and_then(|_| sin.flush())
    } else {
        return Err("No hay stdin disponible.".into());
    };
    write_res.map_err(|e| e.to_string())?;
    st.push_log(format!("> {command}"));
    Ok(())
}

fn send_http(mut stream: TcpStream, status: &str, content_type: &str, body: &[u8]) {
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body);
}

fn handle_client(mut stream: TcpStream, state: Arc<Mutex<ServerState>>) {
    let mut buf = [0u8; 65536];
    let n = match stream.read(&mut buf) {
        Ok(n) if n > 0 => n,
        _ => return,
    };
    let req = String::from_utf8_lossy(&buf[..n]);
    let mut lines = req.lines();
    let first = match lines.next() {
        Some(l) => l,
        None => return,
    };
    let parts: Vec<&str> = first.split_whitespace().collect();
    if parts.len() < 2 {
        return;
    }
    let method = parts[0];
    let full_path = parts[1];
    let (path, query) = match full_path.split_once('?') {
        Some((p, q)) => (p, q),
        None => (full_path, ""),
    };

    // Extract body after \r\n\r\n (handle larger bodies if Content-Length exceeds first read)
    let mut body_bytes = Vec::new();
    if let Some(pos) = req.find("\r\n\r\n") {
        let content_len: usize = req[..pos]
            .lines()
            .find_map(|l| {
                let lower = l.to_ascii_lowercase();
                if lower.starts_with("content-length:") {
                    lower[15..].trim().parse().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        body_bytes.extend_from_slice(&buf[pos + 4..n]);
        while body_bytes.len() < content_len {
            let mut extra = [0u8; 16384];
            match stream.read(&mut extra) {
                Ok(0) | Err(_) => break,
                Ok(m) => body_bytes.extend_from_slice(&extra[..m]),
            }
        }
        if body_bytes.len() > content_len && content_len > 0 {
            body_bytes.truncate(content_len);
        }
    }
    let body = String::from_utf8_lossy(&body_bytes).to_string();

    match (method, path) {
        ("GET", "/") => send_http(stream, "200 OK", "text/html; charset=utf-8", INDEX_HTML.as_bytes()),
        ("GET", "/api/status") => {
            let mut st = state.lock().unwrap();
            let running = st.is_running();
            let logs_json: Vec<String> = st.logs.iter().map(|l| format!("\"{}\"", json_escape(l))).collect();
            let json = format!(
                "{{\"running\":{},\"ram\":{},\"logs\":[{}]}}",
                running,
                st.ram_gb,
                logs_json.join(",")
            );
            send_http(stream, "200 OK", "application/json; charset=utf-8", json.as_bytes());
        }
        ("POST", "/api/start") => match start_server(&state) {
            Ok(_) => send_http(stream, "200 OK", "application/json", b"{\"ok\":true}"),
            Err(e) => send_http(stream, "400 Bad Request", "application/json", format!("{{\"error\":\"{}\"}}", json_escape(&e)).as_bytes()),
        },
        ("POST", "/api/stop") => match send_cmd(&state, "stop") {
            Ok(_) => send_http(stream, "200 OK", "application/json", b"{\"ok\":true}"),
            Err(e) => send_http(stream, "400 Bad Request", "application/json", format!("{{\"error\":\"{}\"}}", json_escape(&e)).as_bytes()),
        },
        ("POST", "/api/kill") => {
            let mut st = state.lock().unwrap();
            let mut killed = false;
            if let Some(ref mut c) = st.child {
                let _ = c.kill();
                killed = true;
            }
            if killed {
                st.push_log("[PANEL] Proceso terminado forzadamente.".to_string());
            }
            st.child = None;
            st.stdin = None;
            send_http(stream, "200 OK", "application/json", b"{\"ok\":true}");
        }
        ("POST", "/api/cmd") => {
            let cmd_str = body.trim();
            match send_cmd(&state, cmd_str) {
                Ok(_) => send_http(stream, "200 OK", "application/json", b"{\"ok\":true}"),
                Err(e) => send_http(stream, "400 Bad Request", "application/json", format!("{{\"error\":\"{}\"}}", json_escape(&e)).as_bytes()),
            }
        }
        ("GET", "/api/files") => {
            let rel = query.strip_prefix("dir=").map(url_decode).unwrap_or_default();
            if let Some(dir_path) = safe_path(&rel) {
                if let Ok(entries) = fs::read_dir(&dir_path) {
                    let mut items = Vec::new();
                    for ent in entries.flatten() {
                        let name = ent.file_name().to_string_lossy().to_string();
                        let is_dir = ent.file_type().map(|t| t.is_dir()).unwrap_or(false);
                        let size = ent.metadata().map(|m| m.len()).unwrap_or(0);
                        items.push((!is_dir, name, is_dir, size));
                    }
                    items.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.to_lowercase().cmp(&b.1.to_lowercase())));
                    let arr: Vec<String> = items
                        .into_iter()
                        .map(|(_, name, is_dir, size)| {
                            format!("{{\"name\":\"{}\",\"dir\":{},\"size\":{}}}", json_escape(&name), is_dir, size)
                        })
                        .collect();
                    let json = format!("{{\"dir\":\"{}\",\"items\":[{}]}}", json_escape(&rel), arr.join(","));
                    send_http(stream, "200 OK", "application/json; charset=utf-8", json.as_bytes());
                    return;
                }
            }
            send_http(stream, "400 Bad Request", "application/json", b"{\"error\":\"Ruta invalida\"}");
        }
        ("GET", "/api/file") => {
            let rel = query.strip_prefix("path=").map(url_decode).unwrap_or_default();
            if let Some(p) = safe_path(&rel) {
                if let Ok(content) = fs::read_to_string(&p) {
                    send_http(stream, "200 OK", "text/plain; charset=utf-8", content.as_bytes());
                    return;
                }
            }
            send_http(stream, "400 Bad Request", "text/plain", b"No se pudo leer el archivo (o es binario).");
        }
        ("POST", "/api/file") => {
            let rel = query.strip_prefix("path=").map(url_decode).unwrap_or_default();
            if let Some(p) = safe_path(&rel) {
                if fs::write(&p, body.as_bytes()).is_ok() {
                    send_http(stream, "200 OK", "application/json", b"{\"ok\":true}");
                    return;
                }
            }
            send_http(stream, "400 Bad Request", "application/json", b"{\"error\":\"No se pudo guardar\"}");
        }
        _ => send_http(stream, "404 Not Found", "text/plain", b"Not Found"),
    }
}

fn main() {
    let state = Arc::new(Mutex::new(ServerState::new()));
    let addr = format!("127.0.0.1:{PORT}");
    let listener = TcpListener::bind(&addr).expect("No se pudo abrir el puerto 8090");
    println!("==============================================");
    println!(" Panel Rust Minecraft activo en:");
    println!(" http://{addr}");
    println!(" Servidor: {SERVER_DIR}");
    println!("==============================================");

    for stream in listener.incoming().flatten() {
        let st = Arc::clone(&state);
        thread::spawn(move || handle_client(stream, st));
    }
}

const INDEX_HTML: &str = r#"<!DOCTYPE html>
<html lang="es">
<head>
<meta charset="utf-8">
<title>Panel Rust - Server de pruebas</title>
<style>
  :root { --bg:#0f1219; --card:#171c26; --border:#273042; --text:#e6ebf5; --muted:#8b95ab; --accent:#3b82f6; --green:#22c55e; --red:#ef4444; --amber:#f59e0b; }
  * { box-sizing:border-box; font-family: system-ui, -apple-system, sans-serif; }
  body { margin:0; background:var(--bg); color:var(--text); display:flex; flex-direction:column; height:100vh; }
  header { padding:12px 20px; background:var(--card); border-bottom:1px solid var(--border); display:flex; align-items:center; justify-content:space-between; }
  .badge { padding:4px 10px; border-radius:999px; font-size:12px; font-weight:700; }
  .on { background:#14532d; color:#86efac; }
  .off { background:#450a0a; color:#fca5a5; }
  .tabs { display:flex; gap:8px; }
  button { border:0; border-radius:6px; padding:8px 14px; font-weight:600; cursor:pointer; color:#fff; background:var(--border); }
  button:hover { filter:brightness(1.15); }
  .btn-green { background:var(--green); color:#052e16; }
  .btn-amber { background:var(--amber); color:#451a03; }
  .btn-red { background:var(--red); }
  .btn-blue { background:var(--accent); }
  main { flex:1; overflow:hidden; padding:16px; display:flex; flex-direction:column; gap:12px; }
  .panel { display:none; flex:1; overflow:hidden; flex-direction:column; gap:10px; }
  .panel.active { display:flex; }
  #logs { flex:1; background:#090b10; border:1px solid var(--border); border-radius:8px; padding:12px; font-family:Consolas, monospace; font-size:13px; overflow:auto; white-space:pre-wrap; line-height:1.45; }
  .cmd-bar { display:flex; gap:8px; }
  input, textarea { background:#0b0e14; color:var(--text); border:1px solid var(--border); border-radius:6px; padding:9px 12px; font-family:Consolas, monospace; font-size:13px; }
  input { flex:1; }
  .split { display:grid; grid-template-columns:300px 1fr; gap:12px; flex:1; overflow:hidden; }
  .filelist { background:var(--card); border:1px solid var(--border); border-radius:8px; overflow:auto; padding:8px; }
  .fitem { padding:6px 10px; border-radius:5px; cursor:pointer; display:flex; justify-content:space-between; font-size:13px; }
  .fitem:hover { background:#222a3a; }
  .editor-wrap { display:flex; flex-direction:column; gap:8px; overflow:hidden; }
  #editor { flex:1; resize:none; }
</style>
</head>
<body>
<header>
  <div style="display:flex;align-items:center;gap:12px;">
    <strong>Minecraft Rust Panel</strong>
    <span id="statusBadge" class="badge off">APAGADO</span>
  </div>
  <div class="tabs">
    <button class="btn-blue" onclick="showTab('console')">Consola</button>
    <button onclick="showTab('files'); loadDir('');">Archivos</button>
    <button onclick="showTab('props'); loadProps();">server.properties</button>
  </div>
  <div style="display:flex;gap:8px;">
    <button class="btn-green" onclick="post('/api/start')">Iniciar</button>
    <button class="btn-amber" onclick="post('/api/stop')">Detener</button>
    <button class="btn-red" onclick="post('/api/kill')">Forzar</button>
  </div>
</header>
<main>
  <div id="tab-console" class="panel active">
    <div id="logs"></div>
    <form class="cmd-bar" onsubmit="sendCmd(event)">
      <input id="cmdInput" placeholder="Escribe un comando (ej: sk reload samurai_oni_armor, op jugador, stop)..." autocomplete="off">
      <button class="btn-blue" type="submit">Enviar</button>
    </form>
  </div>
  <div id="tab-files" class="panel">
    <div style="display:flex;justify-content:space-between;align-items:center;">
      <div id="curPath" style="color:var(--muted);font-size:13px;">/</div>
      <div style="display:flex;gap:8px;">
        <button onclick="upDir()">Subir carpeta</button>
        <button class="btn-green" onclick="saveFile()">Guardar archivo</button>
      </div>
    </div>
    <div class="split">
      <div class="filelist" id="fileList"></div>
      <div class="editor-wrap">
        <div id="editingName" style="font-size:13px;color:var(--muted);">Selecciona un archivo de texto/config</div>
        <textarea id="editor" spellcheck="false"></textarea>
      </div>
    </div>
  </div>
  <div id="tab-props" class="panel">
    <div style="display:flex;justify-content:space-between;align-items:center;">
      <span style="color:var(--muted);font-size:13px;">Edicion directa de server.properties</span>
      <button class="btn-green" onclick="saveProps()">Guardar server.properties</button>
    </div>
    <textarea id="propsEditor" style="flex:1;resize:none;" spellcheck="false"></textarea>
  </div>
</main>
<script>
let curDir = '';
let curFile = '';
function showTab(t) {
  document.querySelectorAll('.panel').forEach(p => p.classList.remove('active'));
  document.getElementById('tab-' + t).classList.add('active');
}
async function post(url, body='') {
  const r = await fetch(url, { method:'POST', body });
  if (!r.ok) { const j = await r.json().catch(()=>({})); alert(j.error || 'Error'); }
  refresh();
}
async function sendCmd(e) {
  e.preventDefault();
  const inp = document.getElementById('cmdInput');
  if (!inp.value.trim()) return;
  await post('/api/cmd', inp.value);
  inp.value = '';
}
async function refresh() {
  try {
    const r = await fetch('/api/status');
    const d = await r.json();
    const b = document.getElementById('statusBadge');
    b.textContent = d.running ? 'ENCENDIDO' : 'APAGADO';
    b.className = 'badge ' + (d.running ? 'on' : 'off');
    const logs = document.getElementById('logs');
    const atBottom = logs.scrollTop + logs.clientHeight >= logs.scrollHeight - 25;
    logs.textContent = d.logs.join('\n');
    if (atBottom) logs.scrollTop = logs.scrollHeight;
  } catch {}
}
async function loadDir(dir) {
  curDir = dir;
  document.getElementById('curPath').textContent = '/' + dir;
  const r = await fetch('/api/files?dir=' + encodeURIComponent(dir));
  const d = await r.json();
  const list = document.getElementById('fileList');
  list.innerHTML = '';
  d.items.forEach(it => {
    const div = document.createElement('div');
    div.className = 'fitem';
    div.innerHTML = `<span>${it.dir ? '📁 ' : '📄 '}${it.name}</span><span style="color:var(--muted)">${it.dir ? '' : it.size + ' B'}</span>`;
    div.onclick = () => {
      const next = dir ? dir + '/' + it.name : it.name;
      if (it.dir) loadDir(next); else openFile(next);
    };
    list.appendChild(div);
  });
}
function upDir() {
  if (!curDir) return;
  const parts = curDir.split('/');
  parts.pop();
  loadDir(parts.join('/'));
}
async function openFile(path) {
  curFile = path;
  document.getElementById('editingName').textContent = path;
  const r = await fetch('/api/file?path=' + encodeURIComponent(path));
  document.getElementById('editor').value = await r.text();
}
async function saveFile() {
  if (!curFile) return;
  await post('/api/file?path=' + encodeURIComponent(curFile), document.getElementById('editor').value);
  alert('Archivo guardado');
}
async function loadProps() {
  const r = await fetch('/api/file?path=server.properties');
  document.getElementById('propsEditor').value = await r.text();
}
async function saveProps() {
  await post('/api/file?path=server.properties', document.getElementById('propsEditor').value);
  alert('server.properties guardado');
}
setInterval(refresh, 1000);
refresh();
</script>
</body>
</html>
"#;
