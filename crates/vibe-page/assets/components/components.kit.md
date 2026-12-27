## Components
Any v- tag takes tone and size="sm|lg"; content goes in children.
- Layout: <v-hero title eyebrow>subtitle, badges, buttons</v-hero> <v-section title icon> <v-toc></v-toc> <v-grid cols="2|3|4|auto"> <v-split ratio="1:2"> <v-card title icon href>…<footer>…</footer></v-card> <v-divider label>
- Inline: <v-badge variant="solid|soft|outline" pill size="sm"> <v-button href variant="solid|soft|ghost"> <v-delta value="-3%" invert> <v-avatars><v-avatar name="Jane Doe"></v-avatars> <v-tooltip tip="…">text</v-tooltip>
- Data: <v-stats><v-stat label value="42" unit delta="+5%" icon></v-stats> <v-kv><v-kv-item key value></v-kv> <v-progress value max label> <v-ring value max label> <v-steps current="2"><v-step title>…</v-steps> <v-timeline><v-event when title icon>…</v-event></v-timeline> <v-checklist title><li done>…</li></v-checklist> <v-compare>two v-cards</v-compare>
- <v-icon name>: check x alert info star clock calendar user users git-branch git-commit git-pull-request bug rocket zap flame chart database server cloud lock key file folder link search settings terminal code package cpu globe mail bell heart thumbs-up trending-up trending-down arrow-right external
