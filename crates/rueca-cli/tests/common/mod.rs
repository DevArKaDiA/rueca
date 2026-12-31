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
