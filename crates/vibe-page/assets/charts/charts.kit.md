## Charts
Never plot or draw SVG yourself: write a table and the kit charts it. First column = labels (or dates), each other column = a series named by its th; cells plain numbers or 12%, $5, 3 s, 4 MB.
- <v-chart type="bar|hbar|stacked|line|area|pie|donut|scatter" title="…" unit="%|$|ms|…" height="300"><table>…</table></v-chart>
- <table data-chart="line">: same, shorter
- <v-spark values="3,5,2,8" type="line|bar" tone="ok"></v-spark>: inline trend, fits in a td
