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

/// Runs core, components and motion against a stub DOM: the helpers they
/// add to `Vibe` (tokenizer, icons, slugs, `onVisible`) and that loading
/// them on a page without the browser's extras doesn't throw.
const KIT_HARNESS: &str = r#"
const vm = require('vm');
const fs = require('fs');
const assert = require('assert');
const ids = new Set(['taken']);
const fakeEl = () => ({ attrs: {}, setAttribute(k, v) { this.attrs[k] = v; }, innerHTML: '' });
const ctx = {
  document: {
    readyState: 'complete',
    querySelector() { return null; },
    querySelectorAll() { return []; },
    addEventListener() {},
    getElementById(id) { return ids.has(id) ? {} : null; },
    createElementNS: fakeEl,
  },
  setTimeout() {},
  console,
};
ctx.window = { addEventListener() {}, matchMedia() { return { matches: false }; }, console };
vm.createContext(ctx);
for (const file of process.argv.slice(2)) vm.runInContext(fs.readFileSync(file, 'utf8'), ctx);
const V = ctx.window.Vibe;
for (const f of ['icon', 'slug', 'tokenize', 'onVisible']) assert.strictEqual(typeof V[f], 'function', f);

// Icons: the bundled set, nothing for unknown names.
const G = 'gi' + 't-';
const names = ['check', 'x', 'alert', 'info', 'star', 'clock', 'calendar', 'user', 'users', G + 'branch',
  G + 'commit', G + 'pull-request', 'bug', 'rocket', 'zap', 'flame', 'chart', 'database', 'server', 'cloud',
  'lock', 'key', 'file', 'folder', 'link', 'search', 'settings', 'terminal', 'code', 'package', 'cpu', 'globe',
  'mail', 'bell', 'heart', 'thumbs-up', 'trending-up', 'trending-down', 'arrow-right', 'external'];
for (const n of names) {
  const svg = V.icon(n);
  assert.ok(svg && /<(path|circle|rect|line|polyline|ellipse)/.test(svg.innerHTML), n);
  assert.strictEqual(svg.attrs.viewBox, '0 0 24 24');
}
assert.strictEqual(V.icon('nope'), null);
assert.strictEqual(V.icon('toString'), null);

// Slugs are unique on the page.
assert.strictEqual(V.slug('Hello, World!'), 'hello-world');
assert.strictEqual(V.slug('Taken'), 'taken-2');
assert.strictEqual(V.slug('!!!'), 'section');

// Tokenizer: classes per language; the text always survives whole.
const tok = (src, lang) => {
  const t = Array.from(V.tokenize(src, lang), (x) => Array.from(x));
  assert.strictEqual(t.map((x) => x[1]).join(''), src, lang);
  return t.filter((x) => x[0]).map((x) => x[0] + ':' + x[1]);
};
assert.deepStrictEqual(tok('let x = "hi"; // note\nfn go() -> u8 { 42 }', 'rust'),
  ['k:let', 's:"hi"', 'c:// note', 'k:fn', 'f:go', 't:u8', 'n:42']);
assert.deepStrictEqual(tok("const a = `t`; /* c */ load('x')", 'ts'),
  ['k:const', 's:`t`', 'c:/* c */', 'f:load', "s:'x'"]);
assert.deepStrictEqual(tok('def f(): return None  # done', 'py'), ['k:def', 'f:f', 'k:return', 't:None', 'c:# done']);
assert.deepStrictEqual(tok('echo "$HOME" ${X} # hi', 'bash'), ['t:echo', 's:"$HOME"', 'v:${X}', 'c:# hi']);
assert.deepStrictEqual(tok('{"a": 1, "b": true}', 'json'), ['p:"a"', 'n:1', 'p:"b"', 't:true']);
assert.deepStrictEqual(tok('[pkg]\nname = "x" # c', 'toml'), ['g:[pkg]', 'p:name', 's:"x"', 'c:# c']);
assert.deepStrictEqual(tok('key: yes # c', 'yaml'), ['p:key', 't:yes', 'c:# c']);
assert.deepStrictEqual(tok('SELECT a FROM t -- c', 'sql'), ['k:SELECT', 'k:FROM', 'c:-- c']);
assert.deepStrictEqual(tok('<a href="x">t</a>', 'html'), ['g:<a', 'p:href', 's:"x"', 'g:>', 'g:</a', 'g:>']);
assert.deepStrictEqual(tok('a { color: #fff; }', 'css'), ['p:color', 'n:#fff']);
assert.deepStrictEqual(tok('func main() {}', 'go'), ['k:func', 'f:main']);
assert.deepStrictEqual(tok('anything at all', 'cobol'), []);

// Without an IntersectionObserver, onVisible runs right away.
let seen = null;
V.onVisible({ closest() { return null; } }, (el) => { seen = el; });
assert.ok(seen);
console.log('ok');
"#;

#[test]
fn components_and_motion_runtime() {
    let Some(node) = node() else { return };
    let dir = tempfile::tempdir().unwrap();
    let harness = dir.path().join("harness.js");
    std::fs::write(&harness, KIT_HARNESS).unwrap();
    let mut cmd = Command::new(node);
    cmd.arg(&harness);
    for name in ["core", "components", "motion"] {
        let path = dir.path().join(format!("{name}.js"));
        std::fs::write(&path, vibe_page::modules::module(name).unwrap().js).unwrap();
        cmd.arg(path);
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "harness failed:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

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
