//! Smoke tests of the kit's JS with node. Skipped (they pass, saying so)
//! when node isn't installed.

use std::path::Path;
use std::process::Command;

use vibe_page::MODULES;

fn node() -> Option<&'static str> {
    let ok = Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !ok {
        eprintln!("node not found: skipping the JS smoke test");
    }
    ok.then_some("node")
}

fn check(node: &str, path: &Path) {
    let out = Command::new(node)
        .arg("--check")
        .arg(path)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{} failed node --check:\n{}",
        path.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn every_module_script_parses() {
    let Some(node) = node() else { return };
    let dir = tempfile::tempdir().unwrap();
    for m in MODULES {
        let path = dir.path().join(format!("{}.js", m.name));
        std::fs::write(&path, m.js).unwrap();
        check(node, &path);
    }
    let all = dir.path().join("assembled.js");
    std::fs::write(&all, vibe_page::assembled_js()).unwrap();
    check(node, &all);
}

/// Runs core.js against a stub DOM and checks the column-type detector and
/// value parser that tables (and charts, #155) rely on.
const HARNESS: &str = r#"
const vm = require('vm');
const fs = require('fs');
const assert = require('assert');
const ctx = {
  document: { readyState: 'complete', querySelector() { return null; }, addEventListener() {} },
  setTimeout() {},
  console,
};
// A fragment element with id="Vibe" would appear as window.Vibe.
const hijack = { id: 'Vibe', register: 'not a function' };
ctx.window = { addEventListener() {}, matchMedia() { return { matches: false }; }, console, Vibe: hijack };
vm.createContext(ctx);
vm.runInContext(fs.readFileSync(process.argv[2], 'utf8'), ctx);
const V = ctx.window.Vibe;
assert.notStrictEqual(V, hijack);
for (const f of ['register', 'enhance', 'columnTypes', 'parseValue', 'motion', 'once', 'all']) {
  assert.strictEqual(typeof V[f], 'function', f);
}

const cell = (t) => ({ colSpan: 1, textContent: t, getAttribute() { return null; } });
const row = (...ts) => ({ cells: ts.map(cell), classList: { contains() { return false; } } });
const table = (rows) => ({ tBodies: [{ rows }], rows });

const t = table([
  row('api', '12 MB', '1m 20s', '45%', '$1,200.50', '1,234', '+3.2%', '1.2M', '2:05'),
  row('web', '3.5 GB', '250ms', '-2.5 %', '€30', '12.5', '−1%', '800k', '1:02:03'),
  row('db', '—', '2h', 'n/a', '-$5', '', '0%', '7', '0:59'),
]);
const types = Array.from(V.columnTypes(t), (c) => c.type);
assert.deepStrictEqual(types, [
  'text', 'size', 'duration', 'percent', 'currency', 'number', 'percent', 'number', 'duration',
]);
assert.strictEqual(V.columnTypes(t)[0].numeric, false);
assert.strictEqual(V.columnTypes(t)[1].numeric, true);
// A column mixing kinds is text.
assert.deepStrictEqual(Array.from(V.columnTypes(table([row("12 MB"), row("45%")])), (c) => c.type), ["text"]);

const eq = (text, type, want) => assert.strictEqual(V.parseValue(text, type), want, text + ' as ' + type);
eq('1m 20s', 'duration', 80);
eq('250ms', 'duration', 0.25);
eq('1:02:03', 'duration', 3723);
eq('12 MB', 'size', 12 * 1024 * 1024);
eq('512 B', 'size', 512);
eq('$1,200.50', 'currency', 1200.5);
eq('-$5', 'currency', -5);
eq('€30', 'currency', 30);
eq('45%', 'percent', 45);
eq('−1%', 'percent', -1);
eq('1.2k', 'number', 1200);
eq('1,234', 'number', 1234);
eq('—', 'number', null);
eq('n/a', 'percent', null);

let ran = 0;
V.register('test', () => { ran++; });
V.enhance({ querySelectorAll() { return []; } });
assert.strictEqual(ran, 1);
const o = {};
assert.strictEqual(V.once(o, 'k'), true);
assert.strictEqual(V.once(o, 'k'), false);
assert.strictEqual(V.motion(), true);
console.log('ok');
"#;

#[test]
fn column_types_and_values() {
    let Some(node) = node() else { return };
    let dir = tempfile::tempdir().unwrap();
    let core = dir.path().join("core.js");
    let harness = dir.path().join("harness.js");
    std::fs::write(&core, vibe_page::modules::module("core").unwrap().js).unwrap();
    std::fs::write(&harness, HARNESS).unwrap();
    let out = Command::new(node)
        .arg(&harness)
        .arg(&core)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "harness failed:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
