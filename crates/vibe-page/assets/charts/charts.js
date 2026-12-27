/* Vibe page kit, charts module: <v-chart>, <table data-chart> and
 * <v-spark>, drawn as inline SVG from an ordinary table.
 *
 * The table's first column holds the labels (categories, or dates and
 * times); every other column is a series named by its <th>. The table stays
 * in the page behind a "Show data" toggle. A table that can't be read as
 * numbers stays a plain table, with a short note.
 *
 * Vibe.charts (used by the tests):
 *   parse(table, type)   {labels, times, series:[{name, values, type}], kind,
 *                        symbol} or {error}
 *   ticks(min, max, n)   nice-number axis ticks: {min, max, step, values}
 *   format(v, f, short)  a value in the chart's unit (f: from formatFor)
 *   formatFor(unit, parsed)
 */
(function () {
  'use strict';

  var Vibe = window.Vibe;
  if (!Vibe || typeof Vibe.register !== 'function') return;

  var TYPES = ['bar', 'hbar', 'stacked', 'line', 'area', 'pie', 'donut', 'scatter'];

  /* ---------- Reading a table ---------- */

  function cellText(cell) {
    var v = cell.getAttribute('data-value');
    return (v != null ? v : cell.textContent).replace(/\s+/g, ' ').trim();
  }

  function rowCells(row) {
    var out = [];
    Array.prototype.forEach.call(row.cells, function (cell) {
      for (var i = 0; i < (cell.colSpan || 1); i++) out.push(i === 0 ? cell : null);
    });
    return out;
  }

  function headerRow(table) {
    if (table.tHead && table.tHead.rows.length) return table.tHead.rows[table.tHead.rows.length - 1];
    var first = table.rows[0];
    if (!first || !first.cells.length) return null;
    var allTh = Array.prototype.every.call(first.cells, function (c) {
      return c.tagName === 'TH';
    });
    return allTh ? first : null;
  }

  function bodyRows(table, head) {
    var rows = [];
    Array.prototype.forEach.call(table.tBodies, function (tb) {
      Array.prototype.forEach.call(tb.rows, function (r) {
        if (r === head || (r.classList && r.classList.contains('v-table-empty'))) return;
        rows.push(r);
      });
    });
    return rows;
  }

  /* Dates and times a label can be: 2026-12-01, 2026-12, 2026-12-01 14:30,
     2026-12-01T14:30:00Z, 14:30. Returns a timestamp (ms) or null. */
  var ISO = /^(\d{4})-(\d{2})(?:-(\d{2})(?:[ T](\d{2}):(\d{2})(?::(\d{2}))?(?:\.\d+)?(Z|[+\-]\d{2}:?\d{2})?)?)?$/;
  var CLOCK = /^(\d{1,2}):(\d{2})(?::(\d{2}))?$/;
  function parseTime(s) {
    var m = ISO.exec(s);
    if (m) {
      if (m[7]) return Date.parse(s.replace(' ', 'T'));
      return Date.UTC(+m[1], +m[2] - 1, m[3] ? +m[3] : 1, m[4] ? +m[4] : 0, m[5] ? +m[5] : 0, m[6] ? +m[6] : 0);
    }
    m = CLOCK.exec(s);
    if (m && +m[1] < 24) return ((+m[1] * 60 + +m[2]) * 60 + (m[3] ? +m[3] : 0)) * 1000;
    return null;
  }

  var CURRENCY = /[$€£¥₹]/;

  /* The chart data of a table, or {error: why}. Scatter charts plot the
     first numeric column against the others. */
  function parse(table, type) {
    var head = headerRow(table);
    var rows = bodyRows(table, head);
    if (!rows.length) return { error: 'the table has no rows' };
    var types = Vibe.columnTypes(table);
    var names = head
      ? rowCells(head).map(function (c) {
          return c ? cellText(c) : '';
        })
      : [];
    var grid = rows.map(function (r) {
      return rowCells(r).map(function (c) {
        return c ? cellText(c) : '';
      });
    });
    var width = types.length;
    if (width < 2) return { error: 'it needs a label column and at least one number column' };
    var first = 1;
    if (type === 'scatter' && types[0].numeric) first = 0;
    var series = [];
    for (var c = first; c < width; c++) {
      var name = names[c] || 'Series ' + (series.length + 1);
      if (!types[c].numeric) return { error: 'column "' + name + '" isn’t numeric' };
      var any = false;
      var values = grid.map(function (row) {
        var v = row[c] == null ? null : Vibe.parseValue(row[c], types[c].type);
        if (v != null && isFinite(v)) {
          any = true;
          return v;
        }
        return null;
      });
      if (!any) return { error: 'column "' + name + '" is empty' };
      series.push({ name: name, values: values, type: types[c].type });
    }
    var labels = grid.map(function (row) {
      return row[0] || '';
    });
    var times = labels.map(parseTime);
    var timed = times.every(function (t) {
      return t != null && isFinite(t);
    });
    // The unit kind of the chart: the first series' kind when every
    // series has it, else plain numbers.
    var kinds = series.map(function (s) {
      return s.type;
    });
    if (type === 'scatter') kinds = kinds.slice(1);
    var kind = kinds.length && kinds.every(function (k) {
      return k === kinds[0];
    }) ? kinds[0] : 'number';
    var symbol = '$';
    if (kind === 'currency') {
      grid.some(function (row) {
        for (var i = first; i < row.length; i++) {
          var m = row[i] && CURRENCY.exec(row[i]);
          if (m) {
            symbol = m[0];
            return true;
          }
        }
        return false;
      });
    }
    if (type === 'scatter' && series.length < 2) return { error: 'a scatter chart needs two number columns' };
    return {
      labels: labels,
      times: timed ? times : null,
      series: series,
      kind: kind,
      symbol: symbol,
      xName: names[0] || ''
    };
  }

  Vibe.charts = {
    types: TYPES,
    parse: parse,
    parseTime: parseTime
  };
})();
