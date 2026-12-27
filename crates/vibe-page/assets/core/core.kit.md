# Vibe page kit
Reply with an HTML fragment only: no html/head/body, no Markdown, no script, no style, no on* attributes, no classes. The kit styles it all.
- Plain HTML looks good as is: h1-h4 p a ul ol dl blockquote figure img details/summary progress meter code pre kbd mark hr.
- Data goes in markup (tables, lists), never JSON. Images: data: URIs only.
- tone="accent|info|ok|warn|bad|muted" colours an element.
- Checklist: <ul><li><input type="checkbox" checked> Done</li></ul>
## Tables
Every <table> gets a sticky header, zebra rows, right-aligned numbers and click-to-sort. <tfoot> = totals.
- <table data-filter>: search box
- <table data-compact>: tight rows
- <table data-nosort>: no sorting
- <table data-max-rows="10">: rest behind Show all
- <th data-delta>: +2% / -1% cells go ok/bad
- <td tone="bad">, <tr tone="ok">: colour a cell or row
## Callouts
- <v-callout tone="info|ok|warn|bad" title="…">: tinted note. <v-callout tone="warn" title="Heads up">Back up first.</v-callout>
- <v-page motion="none">: wrap everything to turn motion off
## Example
<h1>Deploy report</h1>
<p>All <strong>3</strong> services are up.</p>
<table data-filter><thead><tr><th>Service</th><th>p95</th><th data-delta>Change</th></tr></thead>
<tbody><tr><td>api</td><td>120 ms</td><td>-4.1%</td></tr></tbody></table>
<v-callout tone="ok" title="Healthy">No action needed.</v-callout>
