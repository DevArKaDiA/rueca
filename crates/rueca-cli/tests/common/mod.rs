//! Shared helpers: a small on-disk project and a `rueca` command builder.

#![allow(dead_code)]

use std::path::{Path, PathBuf};

use assert_cmd::Command;
use serde_json::Value;

pub const MODELS_PY: &str = "class Base:
    def save(self):
        return validate(self)


def validate(obj):
    return obj is not None
";

pub const SERVICE_PY: &str = "\"\"\"Billing service.\"\"\"
from pkg.models import Base, validate


class InvoiceService(Base):
    \"\"\"Issues invoices.\"\"\"

    def issue(self, invoice):
        if validate(invoice):
            return self.save()
        raise ValueError(\"invalid invoice\")


def main():
    svc = InvoiceService()
    svc.issue({\"id\": 1})
";

pub const UTIL_TS: &str = "export function formatAmount(n: number): string {
  return n.toFixed(2);
}

export class Session {
  request(path: string): string {
    return formatAmount(path.length);
  }
}
";

pub const APP_TS: &str = "import { Session, formatAmount } from \"./util\";

export function run(): string {
  const s = new Session();
  return s.request(\"/x\") + formatAmount(2);
}
";

pub fn write(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

/// A temp dir with `proj/` (the working tree) and `store/`.
pub struct Project {
    pub dir: tempfile::TempDir,
    pub root: PathBuf,
    pub store: PathBuf,
}

pub fn python_project() -> Project {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("proj");
    write(&root, "pkg/__init__.py", "");
    write(&root, "pkg/models.py", MODELS_PY);
    write(&root, "pkg/service.py", SERVICE_PY);
    write(&root, "README.md", "# demo\n");
    let root = std::fs::canonicalize(root).unwrap();
    let store = dir.path().join("store");
    Project { dir, root, store }
}

pub fn add_typescript(p: &Project) {
    write(&p.root, "web/src/util.ts", UTIL_TS);
    write(&p.root, "web/src/app.ts", APP_TS);
}

const COMPOSER_JSON: &str = r#"{"autoload": {"psr-4": {"App\\": "app/"}}}"#;

const USER_PHP: &str = r#"<?php

namespace App\Models;

/** An account. */
class User
{
    public function __construct(private string $email)
    {
    }

    public function save(): bool
    {
        return $this->validate();
    }

    private function validate(): bool
    {
        return $this->email !== '';
    }
}
"#;

const CONTROLLER_PHP: &str = r#"<?php

namespace App\Http;

use App\Models\User;

class UserController
{
    public function store(string $email): User
    {
        $user = new User($email);
        $user->save();

        return $user;
    }
}
"#;

/// A Composer project: `composer.json` (PSR-4 `App\` → `app/`), a model and
/// a controller.
pub fn add_php(p: &Project) {
    write(&p.root, "composer.json", COMPOSER_JSON);
    write(&p.root, "app/Models/User.php", USER_PHP);
    write(&p.root, "app/Http/UserController.php", CONTROLLER_PHP);
}

pub fn rueca(store: &Path) -> Command {
    let mut c = Command::cargo_bin("rueca").unwrap();
    c.arg("--store")
        .arg(store)
        .env_remove("RUECA_LOG")
        .env_remove("RUECA_HOME")
        .env_remove("RUECA_EMBED")
        .env_remove("RUECA_EMBED_PRESET")
        .env_remove("RUECA_EXPERIMENTAL_CODE_MODE")
        .env_remove("RUECA_CODE_MODE_TIMING");
    // The developer's own model choice must not leak into a test.
    for var in [
        "RUECA_EMBED_MODEL",
        "RUECA_EMBED_MODEL_SHA256",
        "RUECA_EMBED_INSTRUCTION",
        "RUECA_EMBED_QUERY_PREFIX",
        "RUECA_EMBED_DOCUMENT_PREFIX",
        "RUECA_EMBED_POOLING",
        "RUECA_MODELS_FILE",
        "RUECA_EMBED_BACKEND",
        "RUECA_EMBED_SWITCH_COVERAGE",
        "RUECA_VECTOR_DIR",
        "RUECA_EMBED_ENDPOINT",
        "RUECA_EMBED_ENDPOINT_MODEL",
        "RUECA_EMBED_ENDPOINT_KEY",
        "RUECA_RERANK",
        "RUECA_RERANK_PRESET",
        "RUECA_RERANK_K",
        "RUECA_RERANK_ENDPOINT",
        "RUECA_RERANK_ENDPOINT_MODEL",
        "RUECA_RERANK_ENDPOINT_KEY",
    ] {
        c.env_remove(var);
    }
    c
}

pub fn stdout_json(out: &std::process::Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!("{e}: stdout={} stderr={}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
    })
}

/// `rueca index <root> --json`, asserting success.
pub fn index(p: &Project) -> Value {
    let out = rueca(&p.store).arg("index").arg(&p.root).arg("--json").output().unwrap();
    assert!(out.status.success(), "index failed: {}", String::from_utf8_lossy(&out.stderr));
    stdout_json(&out)
}

/// `rueca query <tool> <args> --root <root>`, asserting success. Asserts the
/// alpha shapes: `format: verbose` unless `args` names a format.
pub fn query(p: &Project, tool: &str, mut args: Value) -> Value {
    if let Some(m) = args.as_object_mut() {
        m.entry("format").or_insert_with(|| Value::String("verbose".into()));
    }
    let out = rueca(&p.store).arg("--root").arg(&p.root).args(["query", tool, &args.to_string()]).output().unwrap();
    assert!(
        out.status.success(),
        "{tool} {args}: {} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    stdout_json(&out)
}

/// Qualified names of a list of briefs.
pub fn qns(v: &Value) -> Vec<String> {
    v.as_array().unwrap().iter().map(|b| b["qualified_name"].as_str().unwrap().to_string()).collect()
}

/// One request a [`serve`]d fake saw: its path and JSON body.
#[derive(Debug, Clone)]
pub struct Seen {
    pub path: String,
    pub body: Value,
}

/// A one-thread HTTP/1.1 server on a loopback port that answers each
/// request with `handler`'s JSON (status 200); returns its base URL and
/// the log of requests. Tests stand it in for an endpoint or a provider:
/// no real one is ever called.
pub fn serve(
    handler: impl Fn(&Seen) -> Value + Send + 'static,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<Seen>>>) {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut r = BufReader::new(stream.try_clone().unwrap());
            let mut first = String::new();
            r.read_line(&mut first).unwrap();
            let path = first.split_whitespace().nth(1).unwrap_or_default().to_string();
            let (mut line, mut len) = (String::new(), 0);
            while r.read_line(&mut line).unwrap() > 2 {
                if let Some(v) = line.to_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
                line.clear();
            }
            let mut body = vec![0; len];
            r.read_exact(&mut body).unwrap();
            let req = Seen { path, body: serde_json::from_slice(&body).unwrap_or(Value::Null) };
            log.lock().unwrap().push(req.clone());
            let out = handler(&req).to_string();
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                out.len()
            );
            let _ = stream.write_all(format!("{head}{out}").as_bytes());
        }
    });
    (url, seen)
}
