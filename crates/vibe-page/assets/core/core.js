/* Vibe page kit, core runtime.
 *
 * window.Vibe:
 *   register(name, fn)   add an enhancer; fn(root) runs on the page (and on
 *                        any root passed to enhance). Modules call this.
 *   enhance(root)        run every registered enhancer on root (default:
 *                        document). Enhancers must be safe to run twice.
 *   once(el, key)        true the first time it is called for (el, key).
 *   motion(el)           false under prefers-reduced-motion, or when el
 *                        (or the page) sits in <v-page motion="none">.
 *   columnTypes(table)   per column: {type, numeric}; type is one of
 *                        number, percent, currency, duration, size, text.
 *   parseValue(text, t)  the number a cell of type t stands for, or null.
 *
 * The page stays readable without any of this: content lives in the
 * markup, the script only adds behaviour. */
(function () {
  'use strict';

  // Always a fresh object: a fragment element with id="Vibe" shows up as
  // window.Vibe through named access, and must never become the namespace.
  // Core runs first, so nothing real is lost.
  var Vibe = {};
  window.Vibe = Vibe;
  var enhancers = [];
  var started = false;
  var reduced = window.matchMedia ? window.matchMedia('(prefers-reduced-motion: reduce)') : null;

  function run(name, fn, root) {
    try {
      fn(root);
    } catch (err) {
      if (window.console) console.error('[vibe] ' + name + ':', err);
    }
  }

  Vibe.register = function (name, fn) {
    enhancers.push({ name: name, fn: fn });
    if (started) run(name, fn, document);
  };

  Vibe.enhance = function (root) {
    root = root || document;
    enhancers.forEach(function (e) {
      run(e.name, e.fn, root);
    });
  };

  Vibe.once = function (el, key) {
    var k = '__vibe_' + key;
    if (el[k]) return false;
    el[k] = true;
    return true;
  };

  /* Elements matching sel inside root, root itself included. */
  Vibe.all = function (root, sel) {
    var list = Array.prototype.slice.call(root.querySelectorAll(sel));
    if (root.matches && root.matches(sel)) list.unshift(root);
    return list;
  };

  /* Whether to animate (el: the element about to move, optional). */
  Vibe.motion = function (el) {
    if (reduced && reduced.matches) return false;
    if (document.documentElement && document.documentElement.getAttribute('data-motion') === 'none') return false;
    return !(el && el.closest && el.closest('v-page[motion="none"]'));
  };

  /* ---------- Column types ---------- */

  var EMPTY = /^(|-|\u2013|\u2014|n\/a|na|none|null|\?|\u2026)$/i;
  var NUM = '\\d+(?:[,\\u00a0\\u202f\']\\d{3})*(?:\\.\\d+)?';
  var SIGN = '[+\\-\\u2212]?';
  var PATTERNS = [
    ['percent', new RegExp('^' + SIGN + NUM + '\\s?%$')],
    [
      'currency',
      new RegExp(
        '^' + SIGN + '(?:[$\u20ac\u00a3\u00a5\u20b9]\\s?' + SIGN + NUM + '|' + NUM + '\\s?[$\u20ac\u00a3\u00a5\u20b9])\\s?[kKmMbB]?$'
      )
    ],
    ['size', new RegExp('^' + NUM + '\\s?(?:[kKMGTP]i?B|B|bytes?)$')],
    [
      'duration',
      /^(?:(?:\d+(?:\.\d+)?\s?(?:ms|s|sec|secs|m|min|mins|h|hr|hrs|d|w)\b\s*)+|\d+:\d{2}(?::\d{2})?(?:\.\d+)?)$/
    ],
    ['number', new RegExp('^' + SIGN + '(?:' + NUM + '|\\.\\d+)(?:[eE][+\\-]?\\d+)?\\s?[kKMB]?$')]
  ];
  var SCALE = { k: 1e3, K: 1e3, m: 1e6, M: 1e6, b: 1e9, B: 1e9 };
  var SIZES = { b: 1, k: 1024, m: Math.pow(1024, 2), g: Math.pow(1024, 3), t: Math.pow(1024, 4), p: Math.pow(1024, 5) };
  var UNITS = { ms: 0.001, s: 1, sec: 1, secs: 1, m: 60, min: 60, mins: 60, h: 3600, hr: 3600, hrs: 3600, d: 86400, w: 604800 };

  function cellText(cell) {
    var v = cell.getAttribute('data-value');
    return (v != null ? v : cell.textContent).replace(/\s+/g, ' ').trim();
  }

  function plainNumber(s) {
    s = s.replace(/[,\u00a0\u202f']/g, '').replace('\u2212', '-');
    var m = /^([+\-]?(?:\d+(?:\.\d+)?|\.\d+)(?:[eE][+\-]?\d+)?)\s?([kKmMbB]?)$/.exec(s);
    if (!m) return null;
    var n = parseFloat(m[1]);
    return m[2] ? n * SCALE[m[2]] : n;
  }

  Vibe.parseValue = function (text, type) {
    var s = String(text).replace(/\s+/g, ' ').trim();
    if (EMPTY.test(s)) return null;
    switch (type) {
      case 'percent':
        return plainNumber(s.replace(/\s?%$/, ''));
      case 'currency': {
        var neg = /^[\-\u2212]/.test(s) || /[$\u20ac\u00a3\u00a5\u20b9]\s?[\-\u2212]/.test(s);
        var n = plainNumber(s.replace(/[$\u20ac\u00a3\u00a5\u20b9+\-\u2212]/g, '').trim());
        return n == null ? null : neg ? -n : n;
      }
      case 'size': {
        var m = /^(.*?)\s?([kKMGTP]?)i?B$|^(.*?)\s?bytes?$/.exec(s);
        if (!m) return null;
        var v = plainNumber((m[1] != null ? m[1] : m[3]).trim());
        return v == null ? null : v * SIZES[(m[2] || 'b').toLowerCase()];
      }
      case 'duration': {
        if (s.indexOf(':') > 0) {
          return s.split(':').reduce(function (acc, part) {
            return acc * 60 + parseFloat(part);
          }, 0);
        }
        var total = 0;
        var re = /(\d+(?:\.\d+)?)\s?(ms|secs|sec|s|mins|min|m|hrs|hr|h|d|w)\b/gi;
        var part;
        var any = false;
        while ((part = re.exec(s))) {
          total += parseFloat(part[1]) * UNITS[part[2].toLowerCase()];
          any = true;
        }
        return any ? total : null;
      }
      case 'number':
        return plainNumber(s);
      default:
        return null;
    }
  };

  /* Cells of a row, indexed by column (colspans fill several columns). */
  function cellsByColumn(row) {
    var out = [];
    Array.prototype.forEach.call(row.cells, function (cell) {
      for (var i = 0; i < (cell.colSpan || 1); i++) out.push(i === 0 ? cell : null);
    });
    return out;
  }

  function bodyRows(table) {
    var rows = [];
    Array.prototype.forEach.call(table.tBodies, function (tb) {
      Array.prototype.forEach.call(tb.rows, function (r) {
        if (!r.classList.contains('v-table-empty')) rows.push(r);
      });
    });
    return rows;
  }

  Vibe.columnTypes = function (table) {
    var columns = [];
    bodyRows(table).forEach(function (row) {
      cellsByColumn(row).forEach(function (cell, c) {
        if (!cell) return;
        (columns[c] = columns[c] || []).push(cellText(cell));
      });
    });
    var width = 0;
    Array.prototype.forEach.call(table.rows, function (r) {
      width = Math.max(width, cellsByColumn(r).length);
    });
    var result = [];
    for (var c = 0; c < width; c++) {
      var values = (columns[c] || []).filter(function (v) {
        return !EMPTY.test(v);
      });
      var type = 'text';
      if (values.length) {
        for (var p = 0; p < PATTERNS.length; p++) {
          var re = PATTERNS[p][1];
          if (
            values.every(function (v) {
              return re.test(v);
            })
          ) {
            type = PATTERNS[p][0];
            break;
          }
        }
      }
      result.push({ type: type, numeric: type !== 'text' });
    }
    return result;
  };

  /* ---------- Tables ---------- */

  function el(tag, cls, text) {
    var e = document.createElement(tag);
    if (cls) e.className = cls;
    if (text != null) e.textContent = text;
    return e;
  }

  function headerRow(table) {
    if (table.tHead && table.tHead.rows.length) return table.tHead.rows[table.tHead.rows.length - 1];
    var first = table.rows[0];
    if (!first || !first.cells.length) return null;
    var allTh = Array.prototype.every.call(first.cells, function (c) {
      return c.tagName === 'TH';
    });
    if (!allTh) return null;
    // Promote the header row into a <thead> so it can stick.
    var thead = table.createTHead();
    thead.appendChild(first);
    return first;
  }

  function enhanceTable(table) {
    if (!Vibe.once(table, 'table')) return;
    var wrap = table.parentElement;
    if (!wrap || !wrap.classList.contains('v-table-wrap')) {
      wrap = el('div', 'v-table-wrap');
      table.parentNode.insertBefore(wrap, table);
      wrap.appendChild(table);
    }
    var head = headerRow(table);
    var heads = head ? cellsByColumn(head) : [];
    var types = Vibe.columnTypes(table);
    var rows = bodyRows(table);
    var tbody = table.tBodies[0];
    rows.forEach(function (r, i) {
      r.__vibeIndex = i;
    });

    // Numbers right-aligned; deltas coloured.
    Array.prototype.forEach.call(table.rows, function (row) {
      cellsByColumn(row).forEach(function (cell, c) {
        if (!cell || cell.colSpan > 1) return;
        if (types[c] && types[c].numeric) cell.classList.add('v-num');
      });
    });
    heads.forEach(function (th, c) {
      if (!th || !th.hasAttribute('data-delta')) return;
      Array.prototype.forEach.call(table.rows, function (row) {
        if (row === head) return;
        var cell = cellsByColumn(row)[c];
        if (!cell || cell.hasAttribute('tone')) return;
        var t = cellText(cell);
        var sign = /^[+\u25b2\u2191]/.test(t) ? 1 : /^[\-\u2212\u25bc\u2193]/.test(t) ? -1 : 0;
        if (!sign) return;
        cell.setAttribute('tone', sign > 0 ? 'ok' : 'bad');
        cell.classList.add('v-delta');
      });
    });

    var state = { col: -1, dir: '', query: '', expanded: false };
    var maxRows = parseInt(table.getAttribute('data-max-rows'), 10) || 0;
    var count = null;
    var more = null;

    function refresh() {
      var current = bodyRows(table);
      var q = state.query.toLowerCase();
      var shown = 0;
      var matched = 0;
      current.forEach(function (r) {
        var hit = !q || r.textContent.toLowerCase().indexOf(q) >= 0;
        r.classList.toggle('v-row-filtered', !hit);
        var cut = hit && !q && !state.expanded && maxRows > 0 && matched >= maxRows;
        if (hit) matched++;
        r.classList.toggle('v-row-more', cut);
        var visible = hit && !cut;
        r.classList.toggle('v-zebra', visible && shown % 2 === 1);
        if (visible) shown++;
      });
      table.classList.add('v-striped');
      if (count) {
        count.textContent = q ? matched + ' of ' + current.length : current.length + (current.length === 1 ? ' row' : ' rows');
      }
      if (more) {
        var hidden = matched - shown;
        more.hidden = hidden <= 0;
        more.textContent = 'Show all (' + matched + ')';
      }
    }

    // Sorting.
    if (head && !table.hasAttribute('data-nosort') && rows.length > 1 && tbody) {
      heads.forEach(function (th, c) {
        if (!th || th.colSpan > 1) return;
        th.classList.add('v-sortable');
        th.tabIndex = 0;
        var go = function () {
          sortBy(c, th);
        };
        th.addEventListener('click', go);
        th.addEventListener('keydown', function (e) {
          if (e.key === 'Enter' || e.key === ' ') {
            e.preventDefault();
            go();
          }
        });
      });
    }

    function sortBy(c, th) {
      // ascending -> descending -> original order
      var dir = state.col !== c ? 'ascending' : state.dir === 'ascending' ? 'descending' : state.dir === 'descending' ? '' : 'ascending';
      state.col = dir ? c : -1;
      state.dir = dir;
      heads.forEach(function (h) {
        if (h) h.removeAttribute('aria-sort');
      });
      if (dir) th.setAttribute('aria-sort', dir);
      var type = (types[c] && types[c].type) || 'text';
      var keyed = Array.prototype.slice.call(tbody.rows).map(function (r) {
        var cell = cellsByColumn(r)[c];
        var text = cell ? cellText(cell) : '';
        return { row: r, text: text, value: type === 'text' ? null : Vibe.parseValue(text, type), empty: EMPTY.test(text) };
      });
      var sign = dir === 'descending' ? -1 : 1;
      keyed.sort(function (a, b) {
        if (!dir) return a.row.__vibeIndex - b.row.__vibeIndex;
        if (a.empty !== b.empty) return a.empty ? 1 : -1; // empties last, both ways
        var d;
        if (type !== 'text' && a.value != null && b.value != null) d = a.value - b.value;
        else d = a.text.localeCompare(b.text, undefined, { numeric: true, sensitivity: 'base' });
        return d * sign || a.row.__vibeIndex - b.row.__vibeIndex;
      });
      keyed.forEach(function (k) {
        tbody.appendChild(k.row);
      });
      refresh();
    }

    // Live filter.
    if (table.hasAttribute('data-filter')) {
      var tools = el('div', 'v-table-tools');
      var input = el('input', 'v-table-filter');
      input.type = 'search';
      input.placeholder = 'Filter rows\u2026';
      input.setAttribute('aria-label', 'Filter rows');
      count = el('span', 'v-table-count');
      count.setAttribute('aria-live', 'polite');
      tools.appendChild(input);
      tools.appendChild(count);
      wrap.parentNode.insertBefore(tools, wrap);
      input.addEventListener('input', function () {
        state.query = input.value.trim();
        refresh();
      });
    }

    // Long tables collapse behind "Show all (N)".
    if (maxRows > 0 && rows.length > maxRows) {
      more = el('button', 'v-table-more');
      more.type = 'button';
      more.addEventListener('click', function () {
        state.expanded = true;
        refresh();
      });
      wrap.appendChild(more);
    }

    refresh();
  }

  /* ---------- Other core enhancers ---------- */

  function enhanceChecklists(root) {
    Vibe.all(root, 'li').forEach(function (li) {
      var first = li.firstElementChild;
      if (first && first.tagName === 'P') first = first.firstElementChild;
      if (!first || first.tagName !== 'INPUT' || first.type !== 'checkbox') return;
      li.classList.add('v-task');
      li.classList.toggle('v-done', first.checked);
      if (li.parentElement) li.parentElement.classList.add('v-checklist');
    });
  }

  function enhanceCallouts(root) {
    Vibe.all(root, 'v-callout').forEach(function (c) {
      if (!Vibe.once(c, 'callout')) return;
      c.setAttribute('role', 'note');
      var title = c.getAttribute('title');
      if (title) {
        // Shown by the CSS; moved off title so it isn't also a tooltip.
        c.setAttribute('data-title', title);
        c.removeAttribute('title');
      }
    });
  }

  function enhanceLinks(root) {
    Vibe.all(root, 'a[href]').forEach(function (a) {
      if (/^(https?:)?\/\//i.test(a.getAttribute('href'))) a.setAttribute('data-external', '');
    });
  }

  function enhanceDetails(root) {
    Vibe.all(root, 'details').forEach(function (d) {
      if (!Vibe.once(d, 'details')) return;
      var summary = null;
      Array.prototype.forEach.call(d.children, function (c) {
        if (!summary && c.tagName === 'SUMMARY') summary = c;
      });
      if (!summary) return;
      var body = el('div', 'v-details-body');
      while (summary.nextSibling) body.appendChild(summary.nextSibling);
      d.appendChild(body);
      summary.addEventListener('click', function (e) {
        if (!Vibe.motion(d) || !d.animate) return;
        e.preventDefault();
        var from = d.offsetHeight;
        var closing = d.open;
        if (!closing) d.open = true;
        var to = closing ? summary.offsetHeight + (d.offsetHeight - d.clientHeight) : d.offsetHeight;
        d.style.overflow = 'hidden';
        var anim = d.animate({ height: [from + 'px', to + 'px'] }, { duration: 220, easing: 'cubic-bezier(.2,.7,.2,1)', fill: 'forwards' });
        anim.onfinish = function () {
          if (closing) d.open = false;
          anim.cancel();
          d.style.overflow = '';
        };
      });
    });
  }

  /* A <v-page motion="none"> wrapping the whole fragment turns motion off
     for the page; one around a part only covers that part. */
  function motionSwitch() {
    var main = document.querySelector('main.v-page');
    if (!main) return;
    var kids = main.children;
    var all = kids.length > 0;
    for (var i = 0; i < kids.length; i++) {
      if (!kids[i].matches('v-page[motion="none"]')) all = false;
    }
    if (all) document.documentElement.setAttribute('data-motion', 'none');
  }

  // Print everything: open closed <details> for the printout.
  var reopened = [];
  window.addEventListener('beforeprint', function () {
    Vibe.all(document, 'details:not([open])').forEach(function (d) {
      d.open = true;
      reopened.push(d);
    });
  });
  window.addEventListener('afterprint', function () {
    reopened.forEach(function (d) {
      d.open = false;
    });
    reopened = [];
  });

  Vibe.register('core:motion', motionSwitch);
  Vibe.register('core:tables', function (root) {
    Vibe.all(root, 'table').forEach(enhanceTable);
  });
  Vibe.register('core:checklists', enhanceChecklists);
  Vibe.register('core:callouts', enhanceCallouts);
  Vibe.register('core:links', enhanceLinks);
  Vibe.register('core:details', enhanceDetails);

  function start() {
    if (started) return;
    started = true;
    Vibe.enhance(document);
  }
  // Every module's script comes after this one; start once they have all
  // registered.
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', start);
  else setTimeout(start, 0);
})();
