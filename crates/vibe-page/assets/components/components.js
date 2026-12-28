/* Vibe page kit, components module: layout, inline pieces, data display,
 * interactive widgets and code.
 *
 * Every v-* element is light DOM: its content stays in child markup and
 * these enhancers only add structure and behaviour around it. Each one is
 * safe to run twice (Vibe.once). One-time animations go through
 * Vibe.onVisible (the motion module) and are skipped when Vibe.motion(el)
 * says no.
 *
 * Adds to window.Vibe:
 *   icon(name)   an inline <svg> of a bundled icon, or null.
 *   slug(text)   a page-unique id made from text. */
(function () {
  'use strict';

  var V = window.Vibe;
  if (!V || typeof V.register !== 'function') return;
  var SVGNS = 'http://www.w3.org/2000/svg';
  var slice = Array.prototype.slice;

  /* ---------- Helpers ---------- */

  function el(tag, cls, text) {
    var e = document.createElement(tag);
    if (cls) e.className = cls;
    if (text != null) e.textContent = text;
    return e;
  }

  function attr(e, name) {
    var v = e.getAttribute(name);
    return v == null ? '' : v.trim();
  }

  function kids(e) {
    return slice.call(e.children);
  }

  /* Moves every child node of from into to. */
  function moveKids(from, to, skip) {
    slice.call(from.childNodes).forEach(function (n) {
      if (!skip || !skip(n)) to.appendChild(n);
    });
    return to;
  }

  function isTag(n, tag) {
    return n.nodeType === 1 && n.tagName.toLowerCase() === tag;
  }

  /* fn(e) once e is on screen (or right away without the motion module). */
  function visible(e, fn) {
    if (typeof V.onVisible === 'function') V.onVisible(e, fn);
    else fn(e);
  }

  /* The title attribute, moved to data-title so it isn't also a tooltip. */
  function takeTitle(e) {
    var t = e.getAttribute('title');
    if (t != null) {
      e.setAttribute('data-title', t);
      e.removeAttribute('title');
    }
    return (e.getAttribute('data-title') || '').trim();
  }

  /* Links the kit makes stay on http(s), mailto, anchors and relative paths. */
  function safeHref(href) {
    return !!href && !/^[\s\u0000-\u001f]*(javascript|vbscript|data|file):/i.test(href);
  }

  V.slug = function (text) {
    var base =
      String(text)
        .toLowerCase()
        .replace(/[^\w\u00c0-\uffff]+/g, '-')
        .replace(/^-+|-+$/g, '')
        .slice(0, 60) || 'section';
    var id = base;
    for (var n = 2; document.getElementById(id); n++) id = base + '-' + n;
    return id;
  };

  /* Icons: a subset of Lucide (https://lucide.dev), lucide-static 1.96.0.
     ISC License, Copyright (c) Lucide Icons and Contributors; parts derived
     from Feather (MIT, Copyright (c) 2013-2023 Cole Bemis). Each entry is
     the inner markup of a 24x24 stroke icon. */
  var ICONS = {
    'check': '<path d="M20 6 9 17l-5-5"/>',
    'x': '<path d="M18 6 6 18"/><path d="m6 6 12 12"/>',
    'alert': '<path d="m21.73 18-8-14a2 2 0 0 0-3.48 0l-8 14A2 2 0 0 0 4 21h16a2 2 0 0 0 1.73-3"/><path d="M12 9v4"/><path d="M12 17h.01"/>',
    'info': '<circle cx="12" cy="12" r="10"/><path d="M12 16v-4"/><path d="M12 8h.01"/>',
    'star': '<path d="M11.525 2.295a.53.53 0 0 1 .95 0l2.31 4.679a2.12 2.12 0 0 0 1.595 1.16l5.166.756a.53.53 0 0 1 .294.904l-3.736 3.638a2.12 2.12 0 0 0-.611 1.878l.882 5.14a.53.53 0 0 1-.771.56l-4.618-2.428a2.12 2.12 0 0 0-1.973 0L6.396 21.01a.53.53 0 0 1-.77-.56l.881-5.139a2.12 2.12 0 0 0-.611-1.879L2.16 9.795a.53.53 0 0 1 .294-.906l5.165-.755a2.12 2.12 0 0 0 1.597-1.16z"/>',
    'clock': '<circle cx="12" cy="12" r="10"/><path d="M12 6v6l4 2"/>',
    'calendar': '<path d="M8 2v3"/><path d="M16 2v3"/><rect x="3" y="3" width="18" height="18" rx="2"/><path d="M3 9h18"/>',
    'user': '<path d="M19 21v-2a4 4 0 0 0-4-4H9a4 4 0 0 0-4 4v2"/><circle cx="12" cy="7" r="4"/>',
    'users': '<path d="M16 21v-2a4 4 0 0 0-4-4H6a4 4 0 0 0-4 4v2"/><path d="M16 3.128a4 4 0 0 1 0 7.744"/><path d="M22 21v-2a4 4 0 0 0-3-3.87"/><circle cx="9" cy="7" r="4"/>',
    'git-branch': '<path d="M15 6a9 9 0 0 0-9 9V3"/><circle cx="18" cy="6" r="3"/><circle cx="6" cy="18" r="3"/>',
    'git-commit': '<circle cx="12" cy="12" r="3"/><line x1="3" x2="9" y1="12" y2="12"/><line x1="15" x2="21" y1="12" y2="12"/>',
    'git-pull-request': '<circle cx="18" cy="18" r="3"/><circle cx="6" cy="6" r="3"/><path d="M13 6h3a2 2 0 0 1 2 2v7"/><line x1="6" x2="6" y1="9" y2="21"/>',
    'bug': '<path d="M12 20v-9"/><path d="M14 7a4 4 0 0 1 4 4v3a6 6 0 0 1-12 0v-3a4 4 0 0 1 4-4z"/><path d="M14.12 3.88 16 2"/><path d="M21 21a4 4 0 0 0-3.81-4"/><path d="M21 5a4 4 0 0 1-3.55 3.97"/><path d="M22 13h-4"/><path d="M3 21a4 4 0 0 1 3.81-4"/><path d="M3 5a4 4 0 0 0 3.55 3.97"/><path d="M6 13H2"/><path d="m8 2 1.88 1.88"/><path d="M9 7.13V6a3 3 0 1 1 6 0v1.13"/>',
    'rocket': '<path d="M12 15v5s3.03-.55 4-2c1.08-1.62 0-5 0-5"/><path d="M4.5 16.5c-1.5 1.26-2 5-2 5s3.74-.5 5-2c.71-.84.7-2.13-.09-2.91a2.18 2.18 0 0 0-2.91-.09"/><path d="M9 12a22 22 0 0 1 2-3.95A12.88 12.88 0 0 1 22 2c0 2.72-.78 7.5-6 11a22.4 22.4 0 0 1-4 2z"/><path d="M9 12H4s.55-3.03 2-4c1.62-1.08 5 .05 5 .05"/>',
    'zap': '<path d="M15.914 4a1.5 1.5 0 0 0-2.474-1.561l-9 9A1.5 1.5 0 0 0 5.5 14h4.002a.5.5 0 0 1 .471.666L8.086 20a1.5 1.5 0 0 0 2.475 1.56l9-9A1.5 1.5 0 0 0 18.5 10h-3.997a.5.5 0 0 1-.472-.667z"/>',
    'flame': '<path d="M12 3q1 4 4 6.5t3 5.5a1 1 0 0 1-14 0 5 5 0 0 1 1-3 1 1 0 0 0 5 0c0-2-1.5-3-1.5-5q0-2 2.5-4"/>',
    'chart': '<path d="M3 3v16a2 2 0 0 0 2 2h16"/><path d="M18 17V9"/><path d="M13 17V5"/><path d="M8 17v-3"/>',
    'database': '<ellipse cx="12" cy="5" rx="9" ry="3"/><path d="M3 5v14a9 3 0 0 0 18 0V5"/><path d="M3 12a9 3 0 0 0 18 0"/>',
    'server': '<rect width="20" height="8" x="2" y="2" rx="2" ry="2"/><rect width="20" height="8" x="2" y="14" rx="2" ry="2"/><line x1="6" x2="6.01" y1="6" y2="6"/><line x1="6" x2="6.01" y1="18" y2="18"/>',
    'cloud': '<path d="M17.5 19H9a7 7 0 1 1 6.71-9h1.79a4.5 4.5 0 1 1 0 9"/>',
    'lock': '<rect width="18" height="11" x="3" y="11" rx="2" ry="2"/><path d="M7 11V7a5 5 0 0 1 10 0v4"/>',
    'key': '<path d="m2 21 9.6-9.6"/><path d="m7.5 15.5 2.3 2.3a1 1 0 0 1 0 1.4l-2.1 2.1a1 1 0 0 1-1.4 0L4 19"/><circle cx="15.5" cy="7.5" r="5.5"/>',
    'file': '<path d="M6 22a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h8a2.4 2.4 0 0 1 1.704.706l3.588 3.588A2.4 2.4 0 0 1 20 8v12a2 2 0 0 1-2 2z"/><path d="M14 2v5a1 1 0 0 0 1 1h5"/>',
    'folder': '<path d="M20 20a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.9a2 2 0 0 1-1.69-.9L9.6 3.9A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2Z"/>',
    'link': '<path d="m11 6 1.5-1.5a5 5 0 0 1 8.415 3.51A5 5 0 0 1 19.5 11.5L18 13"/><path d="m13 18-1.5 1.5a5 5 0 0 1-8.415-3.51A5 5 0 0 1 4.5 12.5L6 11"/><path d="m9 15 6-6"/>',
    'search': '<path d="m21 21-4.34-4.34"/><circle cx="11" cy="11" r="8"/>',
    'settings': '<path d="M9.671 4.136a2.34 2.34 0 0 1 4.659 0 2.34 2.34 0 0 0 3.319 1.915 2.34 2.34 0 0 1 2.33 4.033 2.34 2.34 0 0 0 0 3.831 2.34 2.34 0 0 1-2.33 4.033 2.34 2.34 0 0 0-3.319 1.915 2.34 2.34 0 0 1-4.659 0 2.34 2.34 0 0 0-3.32-1.915 2.34 2.34 0 0 1-2.33-4.033 2.34 2.34 0 0 0 0-3.831A2.34 2.34 0 0 1 6.35 6.051a2.34 2.34 0 0 0 3.319-1.915"/><circle cx="12" cy="12" r="3"/>',
    'terminal': '<path d="M12 19h8"/><path d="m4 17 6-6-6-6"/>',
    'code': '<path d="m16 18 6-6-6-6"/><path d="m8 6-6 6 6 6"/>',
    'package': '<path d="M11 21.73a2 2 0 0 0 2 0l7-4A2 2 0 0 0 21 16V8a2 2 0 0 0-1-1.73l-7-4a2 2 0 0 0-2 0l-7 4A2 2 0 0 0 3 8v8a2 2 0 0 0 1 1.73z"/><path d="M12 22V12"/><polyline points="3.29 7 12 12 20.71 7"/><path d="m7.5 4.27 9 5.15"/>',
    'cpu': '<path d="M12 20v2"/><path d="M12 2v2"/><path d="M17 20v2"/><path d="M17 2v2"/><path d="M2 12h2"/><path d="M2 17h2"/><path d="M2 7h2"/><path d="M20 12h2"/><path d="M20 17h2"/><path d="M20 7h2"/><path d="M7 20v2"/><path d="M7 2v2"/><rect x="4" y="4" width="16" height="16" rx="2"/><rect x="8" y="8" width="8" height="8" rx="1"/>',
    'globe': '<circle cx="12" cy="12" r="10"/><path d="M12 2a14.5 14.5 0 0 0 0 20 14.5 14.5 0 0 0 0-20"/><path d="M2 12h20"/>',
    'mail': '<path d="m22 7-8.991 5.727a2 2 0 0 1-2.009 0L2 7"/><rect x="2" y="4" width="20" height="16" rx="2"/>',
    'bell': '<path d="M10.268 21a2 2 0 0 0 3.464 0"/><path d="M3.262 15.326A1 1 0 0 0 4 17h16a1 1 0 0 0 .74-1.673C19.41 13.956 18 12.499 18 8A6 6 0 0 0 6 8c0 4.499-1.411 5.956-2.738 7.326"/>',
    'heart': '<path d="M2 9.5a5.5 5.5 0 0 1 9.591-3.676.56.56 0 0 0 .818 0A5.49 5.49 0 0 1 22 9.5c0 2.29-1.5 4-3 5.5l-5.492 5.313a2 2 0 0 1-3 .019L5 15c-1.5-1.5-3-3.2-3-5.5"/>',
    'thumbs-up': '<path d="M15 5.88 14 10h5.83a2 2 0 0 1 1.92 2.56l-2.33 8A2 2 0 0 1 17.5 22H4a2 2 0 0 1-2-2v-8a2 2 0 0 1 2-2h2.76a2 2 0 0 0 1.79-1.11L12 2a3.13 3.13 0 0 1 3 3.88"/><path d="M7 10v12"/>',
    'trending-up': '<path d="M16 7h6v6"/><path d="m22 7-8.5 8.5-5-5L2 17"/>',
    'trending-down': '<path d="M16 17h6v-6"/><path d="m22 17-8.5-8.5-5 5L2 7"/>',
    'arrow-right': '<path d="M5 12h14"/><path d="m12 5 7 7-7 7"/>',
    'external': '<path d="M15 3h6v6"/><path d="M10 14 21 3"/><path d="M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6"/>',
    'chevron-down': '<path d="m6 9 6 6 6-6"/>',
    'chevron-left': '<path d="m15 18-6-6 6-6"/>',
    'chevron-right': '<path d="m9 18 6-6-6-6"/>',
    'copy': '<rect width="14" height="14" x="8" y="8" rx="2" ry="2"/><path d="M4 16c-1.1 0-2-.9-2-2V4c0-1.1.9-2 2-2h10c1.1 0 2 .9 2 2"/>',
    'folder-open': '<path d="m6 14 1.5-2.9A2 2 0 0 1 9.24 10H20a2 2 0 0 1 1.94 2.5l-1.54 6a2 2 0 0 1-1.95 1.5H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h3.9a2 2 0 0 1 1.69.9l.81 1.2a2 2 0 0 0 1.67.9H18a2 2 0 0 1 2 2v2"/>'
  };

  V.icon = function (name) {
    var body = Object.prototype.hasOwnProperty.call(ICONS, name) ? ICONS[name] : null;
    if (!body) return null;
    var svg = document.createElementNS(SVGNS, 'svg');
    svg.setAttribute('viewBox', '0 0 24 24');
    svg.setAttribute('fill', 'none');
    svg.setAttribute('stroke', 'currentColor');
    svg.setAttribute('stroke-width', '2');
    svg.setAttribute('stroke-linecap', 'round');
    svg.setAttribute('stroke-linejoin', 'round');
    svg.setAttribute('aria-hidden', 'true');
    svg.setAttribute('class', 'v-svg');
    svg.innerHTML = body; // constant markup from ICONS, never page text
    return svg;
  };

  /* The icon named by e's icon attribute, in a span.v-icon-chip. */
  function iconChip(e, cls) {
    var svg = V.icon(attr(e, 'icon'));
    if (!svg) return null;
    var chip = el('span', cls || 'v-icon-chip');
    chip.appendChild(svg);
    return chip;
  }

  function register(name, sel, fn) {
    V.register('components:' + name, function (root) {
      V.all(root, sel).forEach(function (e) {
        if (V.once(e, name)) fn(e);
      });
    });
  }

  /* ---------- Page and layout ---------- */

  var HERO_ACTIONS = /^(v-badge|v-button|v-avatars|v-avatar|v-delta|a)$/;

  register('hero', 'v-hero', function (h) {
    var title = takeTitle(h);
    var eyebrow = attr(h, 'eyebrow');
    var body = el('div', 'v-hero-body');
    var actions = null;
    slice.call(h.childNodes).forEach(function (n) {
      if (n.nodeType === 1 && HERO_ACTIONS.test(n.tagName.toLowerCase())) {
        if (!actions) actions = el('div', 'v-hero-actions');
        actions.appendChild(n);
      } else if (n.nodeType === 3 && !n.textContent.trim() && actions) {
        actions.appendChild(n);
      } else {
        body.appendChild(n);
      }
    });
    if (eyebrow) h.appendChild(el('div', 'v-hero-eyebrow', eyebrow));
    if (title) h.appendChild(el('h1', 'v-hero-title', title));
    if (body.textContent.trim() || body.children.length) h.appendChild(body);
    if (actions) h.appendChild(actions);
  });

  register('section', 'v-section', function (s) {
    var title = takeTitle(s);
    if (!title) return;
    var nested = s.parentElement && s.parentElement.closest('v-section');
    var h = el(nested ? 'h3' : 'h2', 'v-section-title');
    var chip = iconChip(s);
    if (chip) h.appendChild(chip);
    h.appendChild(document.createTextNode(title));
    if (s.id) {
      h.id = s.id;
      s.removeAttribute('id');
    } else {
      h.id = V.slug(title);
    }
    var a = el('a', 'v-anchor', '#');
    a.href = '#' + h.id;
    a.setAttribute('aria-label', 'Link to ' + title);
    h.appendChild(a);
    s.insertBefore(h, s.firstChild);
  });

  /* Headings inside these don't go in the table of contents. */
  var TOC_SKIP = 'v-toc, v-card, v-tab, v-tabs, details, v-carousel, v-dropdown, v-hero, v-compare';

  function headingText(h) {
    var c = h.cloneNode(true);
    V.all(c, '.v-anchor').forEach(function (a) {
      a.remove();
    });
    return c.textContent.replace(/\s+/g, ' ').trim();
  }

  register('toc', 'v-toc', function (t) {
    var scope = t.closest('main') || document.body;
    var heads = slice.call(scope.querySelectorAll('h2, h3')).filter(function (h) {
      return !h.closest(TOC_SKIP) && headingText(h);
    });
    if (!heads.length) {
      t.hidden = true;
      return;
    }
    var nav = el('nav', 'v-toc-nav');
    nav.setAttribute('aria-label', 'Contents');
    nav.appendChild(el('div', 'v-toc-title', takeTitle(t) || 'On this page'));
    var list = el('ol', 'v-toc-list');
    var links = heads.map(function (h) {
      if (!h.id) h.id = V.slug(headingText(h));
      var li = el('li', h.tagName === 'H3' ? 'v-toc-sub' : '');
      var a = el('a', '', headingText(h));
      a.href = '#' + h.id;
      li.appendChild(a);
      list.appendChild(li);
      return a;
    });
    nav.appendChild(list);
    moveKids(t, el('div'));
    t.appendChild(nav);

    // Scrollspy: the last heading above the top fifth of the window.
    var current = -1;
    var queued = false;
    function spy() {
      queued = false;
      var line = Math.min(160, window.innerHeight * 0.25);
      var at = -1;
      for (var i = 0; i < heads.length; i++) {
        if (heads[i].getBoundingClientRect().top <= line) at = i;
        else break;
      }
      var doc = document.documentElement;
      if (window.innerHeight + window.pageYOffset >= doc.scrollHeight - 2) at = heads.length - 1;
      if (at === current) return;
      current = at;
      links.forEach(function (a, i) {
        a.classList.toggle('v-current', i === at);
        if (i === at) a.setAttribute('aria-current', 'location');
        else a.removeAttribute('aria-current');
      });
    }
    window.addEventListener(
      'scroll',
      function () {
        if (!queued) {
          queued = true;
          (window.requestAnimationFrame || setTimeout)(spy);
        }
      },
      { passive: true }
    );
    window.addEventListener('resize', spy);
    spy();
  });

  register('split', 'v-split', function (s) {
    var m = /^\s*(\d+(?:\.\d+)?)\s*[:\/]\s*(\d+(?:\.\d+)?)\s*$/.exec(attr(s, 'ratio'));
    if (m && +m[1] > 0 && +m[2] > 0) {
      s.style.setProperty('--v-ratio', 'minmax(0,' + m[1] + 'fr) minmax(0,' + m[2] + 'fr)');
    }
  });

  register('card', 'v-card', function (c) {
    var title = takeTitle(c);
    var href = attr(c, 'href');
    var chip = iconChip(c);
    var foot = kids(c).filter(function (k) {
      return isTag(k, 'footer');
    });
    var body = moveKids(c, el('div', 'v-card-body'), function (n) {
      return foot.indexOf(n) >= 0;
    });
    if (title || chip) {
      var head = el('div', 'v-card-head');
      if (chip) head.appendChild(chip);
      if (title) head.appendChild(el('span', 'v-card-title', title));
      c.appendChild(head);
    }
    c.appendChild(body);
    foot.forEach(function (f) {
      f.classList.add('v-card-foot');
      c.appendChild(f);
    });
    if (href && safeHref(href)) {
      var a = el('a', 'v-card-link');
      a.href = href;
      a.setAttribute('aria-label', title || headingText(body).slice(0, 80) || href);
      c.appendChild(a);
      c.classList.add('v-linked');
    }
  });

  register('divider', 'v-divider', function (d) {
    var label = attr(d, 'label');
    if (d.textContent.trim()) {
      d.appendChild(moveKids(d, el('span', 'v-divider-label')));
    } else if (label) {
      d.appendChild(el('span', 'v-divider-label', label));
    }
  });

  /* ---------- Small inline pieces ---------- */

  register('icon', 'v-icon', function (i) {
    var svg = V.icon(attr(i, 'name'));
    if (!svg) return;
    moveKids(i, el('span'));
    i.appendChild(svg);
    i.setAttribute('role', 'img');
    i.setAttribute('aria-label', attr(i, 'name'));
  });

  /* +1 for up, -1 for down, 0 for flat or unreadable. */
  function trend(text) {
    var t = String(text).trim();
    if (/^[+\u25b2\u2191]/.test(t)) return 1;
    if (/^[\-\u2212\u25bc\u2193]/.test(t)) return -1;
    return 0;
  }

  /* Fills a v-delta (or a fresh one) showing value. */
  function delta(d, value, invert) {
    V.once(d, 'delta'); // a delta made here is never enhanced again
    var dir = trend(value);
    var good = invert ? -dir : dir;
    d.setAttribute('data-trend', dir > 0 ? 'up' : dir < 0 ? 'down' : 'flat');
    if (!d.hasAttribute('tone')) d.setAttribute('tone', good > 0 ? 'ok' : good < 0 ? 'bad' : 'muted');
    var arrow = V.icon(dir > 0 ? 'trending-up' : dir < 0 ? 'trending-down' : 'arrow-right');
    var chip = el('span', 'v-delta-arrow');
    if (arrow) chip.appendChild(arrow);
    d.appendChild(chip);
    d.appendChild(el('span', 'v-delta-value', value));
    return d;
  }

  register('delta', 'v-delta', function (d) {
    var value = attr(d, 'value') || d.textContent.trim();
    moveKids(d, el('span'));
    delta(d, value, d.hasAttribute('invert'));
  });

  function initials(name) {
    var words = name.replace(/[^\w\s\u00c0-\uffff'-]/g, ' ').trim().split(/\s+/).filter(Boolean);
    if (!words.length) return '?';
    var first = words[0].charAt(0);
    var last = words.length > 1 ? words[words.length - 1].charAt(0) : words[0].charAt(1);
    return (first + (last || '')).toUpperCase();
  }

  var AVATAR_TONES = ['accent', 'info', 'ok', 'warn', 'bad'];

  register('avatar', 'v-avatar', function (a) {
    var name = attr(a, 'name') || a.textContent.trim();
    moveKids(a, el('span'));
    a.textContent = initials(name);
    if (!a.hasAttribute('tone')) {
      var h = 0;
      for (var i = 0; i < name.length; i++) h = (h * 31 + name.charCodeAt(i)) >>> 0;
      a.setAttribute('tone', AVATAR_TONES[h % AVATAR_TONES.length]);
    }
    a.setAttribute('role', 'img');
    a.setAttribute('aria-label', name);
    a.setAttribute('data-name', name);
  });

  register('avatars', 'v-avatars', function (g) {
    g.setAttribute('role', 'group');
  });

  register('tooltip', 'v-tooltip', function (t) {
    if (!attr(t, 'tip')) return;
    t.tabIndex = 0;
    var tip = el('span', 'v-tip', attr(t, 'tip'));
    tip.setAttribute('role', 'tooltip');
    tip.id = V.slug('tip');
    t.setAttribute('aria-describedby', tip.id);
    t.appendChild(tip);
    // Keep the bubble inside the window.
    function place() {
      t.removeAttribute('data-side');
      var r = tip.getBoundingClientRect();
      if (r.top < 4) t.setAttribute('data-side', 'below');
      if (r.left < 4) t.setAttribute('data-align', 'start');
      else if (r.right > window.innerWidth - 4) t.setAttribute('data-align', 'end');
    }
    t.addEventListener('mouseenter', place);
    t.addEventListener('focus', place);
  });

  register('button', 'v-button', function (b) {
    var href = attr(b, 'href');
    if (!href || !safeHref(href)) return;
    var a = moveKids(b, el('a', 'v-button-link'));
    a.href = href;
    if (/^(https?:)?\/\//i.test(href)) a.setAttribute('data-external', '');
    b.appendChild(a);
  });

  /* ---------- Data display ---------- */

  function clamp01(x) {
    return x < 0 ? 0 : x > 1 ? 1 : x;
  }

  function num(v, fallback) {
    var n = parseFloat(String(v).replace(/[,\s]/g, ''));
    return isFinite(n) ? n : fallback;
  }

  function easeOut(t) {
    return 1 - Math.pow(1 - t, 3);
  }

  /* Calls step(eased 0..1) every frame for ms, then step(1). */
  function tween(ms, step) {
    var raf = window.requestAnimationFrame;
    if (!raf) return step(1);
    var start = null;
    raf(function frame(now) {
      if (start == null) start = now;
      var t = Math.min(1, (now - start) / ms);
      step(easeOut(t));
      if (t < 1) raf(frame);
    });
  }

  /* Counts the number inside text ("$1,234.5k") up from zero. */
  function countUp(node, text) {
    var m = /^(\D*?)(\d[\d,]*(?:\.\d+)?|\.\d+)(.*)$/.exec(text);
    if (!m || !V.motion(node)) {
      node.textContent = text;
      return;
    }
    var target = parseFloat(m[2].replace(/,/g, ''));
    var decimals = (m[2].split('.')[1] || '').length;
    var commas = m[2].indexOf(',') >= 0;
    node.textContent = m[1] + (0).toFixed(decimals) + m[3];
    var finished = false;
    finals.push(function () {
      finished = true;
      node.textContent = text;
    });
    visible(node, function () {
      tween(1200, function (p) {
        if (finished) return;
        var v = (target * p).toFixed(decimals);
        if (commas) v = v.replace(/\B(?=(\d{3})+(?!\d))/g, ',');
        node.textContent = p >= 1 ? text : m[1] + v + m[3];
      });
    });
  }

  register('stat', 'v-stat', function (s) {
    var label = attr(s, 'label');
    var value = attr(s, 'value');
    var unit = attr(s, 'unit');
    var d = attr(s, 'delta');
    var note = moveKids(s, el('span', 'v-stat-note'));
    var head = el('div', 'v-stat-head');
    var chip = iconChip(s);
    if (label) head.appendChild(el('span', 'v-stat-label', label));
    if (chip) head.appendChild(chip);
    s.appendChild(head);
    var line = el('div', 'v-stat-line');
    var big = el('span', 'v-stat-value');
    line.appendChild(big);
    if (unit) line.appendChild(el('span', 'v-stat-unit', unit));
    s.appendChild(line);
    var foot = el('div', 'v-stat-foot');
    if (d) foot.appendChild(delta(el('v-delta'), d, s.hasAttribute('invert')));
    if (note.textContent.trim() || note.children.length) foot.appendChild(note);
    if (foot.firstChild) s.appendChild(foot);
    countUp(big, value);
  });

  register('stats', 'v-stats', function (g) {
    g.setAttribute('role', 'list');
    kids(g).forEach(function (k) {
      k.setAttribute('role', 'listitem');
    });
  });

  register('kv-item', 'v-kv-item', function (i) {
    var key = attr(i, 'key');
    var value = i.getAttribute('value');
    var v = el('span', 'v-kv-value');
    if (value != null) v.textContent = value;
    moveKids(i, v);
    i.appendChild(el('span', 'v-kv-key', key));
    i.appendChild(v);
  });

  register('kv', 'v-kv', function () {});

  /* Sets up a one-time fill: el gets --v-fill (0..1) when it shows up. */
  function fillOnView(e, ratio, apply) {
    if (!V.motion(e)) return apply(ratio);
    apply(0);
    visible(e, function () {
      // Flush the zero state first, so the transition runs from it.
      void e.offsetWidth;
      apply(ratio);
    });
  }

  /* Count-ups still running jump to their final text for printing. */
  var finals = [];
  window.addEventListener('beforeprint', function () {
    finals.forEach(function (f) {
      f();
    });
  });

  function ratioOf(e) {
    var max = num(attr(e, 'max'), 100) || 100;
    var value = num(attr(e, 'value'), 0);
    return { value: value, max: max, ratio: clamp01(value / max) };
  }

  function percent(r) {
    return r.max === 100 ? Math.round(r.value) + '%' : r.value + ' / ' + r.max;
  }

  register('progress', 'v-progress', function (p) {
    var r = ratioOf(p);
    var label = attr(p, 'label');
    var extra = moveKids(p, el('span', 'v-progress-note'));
    var head = el('div', 'v-progress-head');
    head.appendChild(el('span', 'v-progress-label', label));
    head.appendChild(el('span', 'v-progress-value', percent(r)));
    var track = el('div', 'v-progress-track');
    var bar = el('div', 'v-progress-bar');
    track.appendChild(bar);
    p.appendChild(head);
    p.appendChild(track);
    if (extra.textContent.trim()) p.appendChild(extra);
    p.setAttribute('role', 'progressbar');
    p.setAttribute('aria-valuenow', String(r.value));
    p.setAttribute('aria-valuemax', String(r.max));
    if (label) p.setAttribute('aria-label', label);
    fillOnView(p, r.ratio, function (x) {
      bar.style.transform = 'scaleX(' + x + ')';
    });
  });

  register('ring', 'v-ring', function (g) {
    var r = ratioOf(g);
    var label = attr(g, 'label');
    var extra = moveKids(g, el('span', 'v-ring-note'));
    var C = 2 * Math.PI * 42;
    var svg = document.createElementNS(SVGNS, 'svg');
    svg.setAttribute('viewBox', '0 0 100 100');
    svg.setAttribute('class', 'v-ring-svg');
    svg.setAttribute('aria-hidden', 'true');
    function circle(cls) {
      var c = document.createElementNS(SVGNS, 'circle');
      c.setAttribute('cx', '50');
      c.setAttribute('cy', '50');
      c.setAttribute('r', '42');
      c.setAttribute('class', cls);
      svg.appendChild(c);
      return c;
    }
    circle('v-ring-track');
    var arc = circle('v-ring-arc');
    arc.style.strokeDasharray = C.toFixed(2);
    var box = el('div', 'v-ring-box');
    box.appendChild(svg);
    var mid = el('div', 'v-ring-mid');
    var val = el('span', 'v-ring-value');
    mid.appendChild(val);
    box.appendChild(mid);
    g.appendChild(box);
    if (label) g.appendChild(el('div', 'v-ring-label', label));
    if (extra.textContent.trim()) g.appendChild(extra);
    g.setAttribute('role', 'img');
    g.setAttribute('aria-label', (label ? label + ': ' : '') + percent(r));
    countUp(val, r.max === 100 ? Math.round(r.value) + '%' : Math.round(r.ratio * 100) + '%');
    fillOnView(g, r.ratio, function (x) {
      arc.style.strokeDashoffset = (C * (1 - x)).toFixed(2);
    });
  });

  register('steps', 'v-steps', function (s) {
    var steps = kids(s).filter(function (k) {
      return isTag(k, 'v-step');
    });
    var current = Math.round(num(attr(s, 'current'), 0));
    s.setAttribute('role', 'list');
    steps.forEach(function (st, i) {
      var n = i + 1;
      var state = n < current ? 'done' : n === current ? 'current' : 'todo';
      st.setAttribute('data-state', state);
      st.setAttribute('role', 'listitem');
      if (state === 'current') st.setAttribute('aria-current', 'step');
      var title = takeTitle(st);
      var body = moveKids(st, el('div', 'v-step-body'));
      var dot = el('span', 'v-step-dot');
      var check = state === 'done' ? V.icon('check') : null;
      if (check) dot.appendChild(check);
      else dot.textContent = String(n);
      st.appendChild(dot);
      var text = el('div', 'v-step-text');
      if (title) text.appendChild(el('div', 'v-step-title', title));
      if (body.textContent.trim() || body.children.length) text.appendChild(body);
      st.appendChild(text);
    });
  });

  register('timeline', 'v-timeline', function (t) {
    t.setAttribute('role', 'list');
    if (!V.motion(t)) return;
    t.classList.add('v-draw');
    visible(t, function () {
      t.classList.add('v-drawn');
    });
  });

  register('event', 'v-event', function (e) {
    var title = takeTitle(e);
    var when = attr(e, 'when');
    var body = moveKids(e, el('div', 'v-event-body'));
    e.setAttribute('role', 'listitem');
    var dot = el('span', 'v-event-dot');
    var svg = V.icon(attr(e, 'icon'));
    if (svg) {
      dot.appendChild(svg);
      dot.classList.add('v-has-icon');
    }
    e.appendChild(dot);
    var text = el('div', 'v-event-text');
    if (when) text.appendChild(el('div', 'v-event-when', when));
    if (title) text.appendChild(el('div', 'v-event-title', title));
    if (body.textContent.trim() || body.children.length) text.appendChild(body);
    e.appendChild(text);
  });

  register('checklist', 'v-checklist', function (c) {
    var items = V.all(c, 'li');
    var done = 0;
    items.forEach(function (li) {
      var on = li.hasAttribute('done');
      if (on) done++;
      li.classList.add('v-check-item');
      var box = el('span', 'v-check-box');
      var svg = on ? V.icon('check') : null;
      if (svg) box.appendChild(svg);
      li.insertBefore(box, li.firstChild);
    });
    var head = el('div', 'v-checklist-head');
    head.appendChild(el('span', 'v-checklist-title', takeTitle(c) || 'Checklist'));
    head.appendChild(el('span', 'v-checklist-count', done + ' / ' + items.length));
    var track = el('div', 'v-checklist-track');
    var bar = el('div', 'v-checklist-bar');
    track.appendChild(bar);
    head.appendChild(track);
    c.insertBefore(head, c.firstChild);
    if (items.length && done === items.length) c.setAttribute('data-complete', '');
    fillOnView(c, items.length ? done / items.length : 0, function (x) {
      bar.style.transform = 'scaleX(' + x + ')';
    });
  });

  register('compare', 'v-compare', function (c) {
    var cards = kids(c);
    if (cards.length < 2) return;
    var vs = el('span', 'v-vs', 'vs');
    vs.setAttribute('aria-hidden', 'true');
    c.insertBefore(vs, cards[1]);
  });

  /* ---------- Interactive ---------- */

  function button(cls, text) {
    var b = el('button', cls, text);
    b.type = 'button';
    return b;
  }

  register('tabs', 'v-tabs', function (t) {
    var panels = kids(t).filter(function (k) {
      return isTag(k, 'v-tab');
    });
    if (!panels.length) return;
    var bar = el('div', 'v-tabs-bar');
    bar.setAttribute('role', 'tablist');
    var ink = el('span', 'v-tabs-ink');
    ink.setAttribute('aria-hidden', 'true');
    var base = V.slug('tabs');
    var buttons = panels.map(function (p, i) {
      var label = attr(p, 'label') || takeTitle(p) || 'Tab ' + (i + 1);
      var b = button('v-tab-button');
      var chip = iconChip(p, 'v-tab-icon');
      if (chip) b.appendChild(chip);
      b.appendChild(document.createTextNode(label));
      b.id = base + '-tab-' + i;
      p.id = p.id || base + '-panel-' + i;
      b.setAttribute('role', 'tab');
      b.setAttribute('aria-controls', p.id);
      p.setAttribute('role', 'tabpanel');
      p.setAttribute('aria-labelledby', b.id);
      p.setAttribute('data-label', label);
      p.tabIndex = 0;
      b.addEventListener('click', function () {
        select(i, true);
      });
      bar.appendChild(b);
      return b;
    });
    bar.appendChild(ink);
    t.insertBefore(bar, t.firstChild);
    var current = -1;
    function moveInk() {
      var b = buttons[current];
      if (!b || !b.offsetWidth) return;
      ink.style.transform = 'translateX(' + b.offsetLeft + 'px) scaleX(' + b.offsetWidth + ')';
    }
    function select(i, focus) {
      if (i === current) return;
      current = i;
      buttons.forEach(function (b, k) {
        var on = k === i;
        b.setAttribute('aria-selected', on ? 'true' : 'false');
        b.tabIndex = on ? 0 : -1;
        panels[k].hidden = !on;
      });
      if (focus) buttons[i].focus();
      moveInk();
    }
    bar.addEventListener('keydown', function (e) {
      var n = buttons.length;
      var to = { ArrowRight: current + 1, ArrowLeft: current - 1, Home: 0, End: n - 1 }[e.key];
      if (to == null) return;
      e.preventDefault();
      select((to + n) % n, true);
    });
    select(0, false);
    // Fonts and layout can still move the buttons; keep the ink under them.
    window.addEventListener('resize', moveInk);
    if (window.ResizeObserver) new ResizeObserver(moveInk).observe(bar);
    setTimeout(moveInk, 60);
  });

  var printing = false;
  window.addEventListener('beforeprint', function () {
    printing = true;
  });
  window.addEventListener('afterprint', function () {
    // The toggle events of the reopened items come after this.
    setTimeout(function () {
      printing = false;
    }, 100);
  });

  register('accordion', 'v-accordion', function (a) {
    if (a.hasAttribute('multi')) return;
    var items = kids(a).filter(function (k) {
      return isTag(k, 'details');
    });
    // Only one open at a time (the first open one wins at the start).
    var seen = false;
    items.forEach(function (d) {
      if (d.open && seen) d.open = false;
      if (d.open) seen = true;
      d.addEventListener('toggle', function () {
        // Printing opens every item on purpose.
        if (!d.open || printing) return;
        items.forEach(function (o) {
          if (o !== d && o.open) o.open = false;
        });
      });
    });
  });

  var openDropdowns = [];

  function closeDropdowns(except) {
    openDropdowns = openDropdowns.filter(function (d) {
      if (d === except) return true;
      d.__vibeClose();
      return false;
    });
  }

  document.addEventListener('click', function (e) {
    openDropdowns.slice().forEach(function (d) {
      if (!d.contains(e.target)) closeDropdowns(null);
    });
  });
  document.addEventListener('keydown', function (e) {
    if (e.key !== 'Escape' || !openDropdowns.length) return;
    var d = openDropdowns[openDropdowns.length - 1];
    closeDropdowns(null);
    d.querySelector('.v-dropdown-button').focus();
  });

  register('dropdown', 'v-dropdown', function (d) {
    var label = attr(d, 'label') || 'Menu';
    var menu = moveKids(d, el('div', 'v-dropdown-menu'));
    var b = button('v-dropdown-button', label);
    var chev = V.icon('chevron-down');
    if (chev) b.appendChild(chev);
    menu.id = V.slug('menu');
    menu.hidden = true;
    b.setAttribute('aria-expanded', 'false');
    b.setAttribute('aria-controls', menu.id);
    d.appendChild(b);
    d.appendChild(menu);
    d.__vibeClose = function () {
      menu.hidden = true;
      d.removeAttribute('data-open');
      b.setAttribute('aria-expanded', 'false');
    };
    b.addEventListener('click', function () {
      if (!menu.hidden) {
        closeDropdowns(null);
        return;
      }
      closeDropdowns(d);
      menu.hidden = false;
      d.setAttribute('data-open', '');
      b.setAttribute('aria-expanded', 'true');
      // Open towards the side with room.
      d.removeAttribute('data-align');
      if (menu.getBoundingClientRect().right > window.innerWidth - 8) d.setAttribute('data-align', 'end');
      openDropdowns.push(d);
    });
    // Following a link in the menu closes it.
    menu.addEventListener('click', function (e) {
      if (e.target.closest && e.target.closest('a')) closeDropdowns(null);
    });
  });

  register('carousel', 'v-carousel', function (c) {
    var slides = kids(c);
    if (!slides.length) return;
    var track = el('div', 'v-carousel-track');
    track.tabIndex = 0;
    track.setAttribute('aria-label', 'Slides');
    slides.forEach(function (s, i) {
      var slide = el('div', 'v-slide');
      slide.setAttribute('role', 'group');
      slide.setAttribute('aria-label', i + 1 + ' of ' + slides.length);
      slide.appendChild(s);
      track.appendChild(slide);
    });
    c.appendChild(track);
    c.setAttribute('role', 'region');
    c.setAttribute('aria-roledescription', 'carousel');
    if (slides.length < 2) return;
    var prev = button('v-carousel-prev');
    var next = button('v-carousel-next');
    prev.setAttribute('aria-label', 'Previous slide');
    next.setAttribute('aria-label', 'Next slide');
    var l = V.icon('chevron-left');
    var r = V.icon('chevron-right');
    if (l) prev.appendChild(l);
    if (r) next.appendChild(r);
    var dots = el('div', 'v-carousel-dots');
    var dotButtons = slides.map(function (s, i) {
      var dot = button('v-carousel-dot');
      dot.setAttribute('aria-label', 'Slide ' + (i + 1));
      dot.addEventListener('click', function () {
        go(i);
      });
      dots.appendChild(dot);
      return dot;
    });
    c.appendChild(prev);
    c.appendChild(next);
    c.appendChild(dots);
    var at = -1;
    function index() {
      return Math.round(track.scrollLeft / Math.max(1, track.clientWidth));
    }
    function go(i) {
      i = Math.max(0, Math.min(slides.length - 1, i));
      track.scrollTo({ left: i * track.clientWidth, behavior: V.motion(c) ? 'smooth' : 'auto' });
      mark(i);
    }
    function mark(i) {
      if (i === at) return;
      at = i;
      dotButtons.forEach(function (d, k) {
        if (k === i) d.setAttribute('aria-current', 'true');
        else d.removeAttribute('aria-current');
      });
      prev.disabled = i === 0;
      next.disabled = i === slides.length - 1;
    }
    prev.addEventListener('click', function () {
      go(index() - 1);
    });
    next.addEventListener('click', function () {
      go(index() + 1);
    });
    track.addEventListener('keydown', function (e) {
      if (e.key === 'ArrowLeft' || e.key === 'ArrowRight') {
        e.preventDefault();
        go(index() + (e.key === 'ArrowRight' ? 1 : -1));
      }
    });
    var queued = false;
    track.addEventListener(
      'scroll',
      function () {
        if (queued) return;
        queued = true;
        setTimeout(function () {
          queued = false;
          mark(index());
        }, 80);
      },
      { passive: true }
    );
    mark(0);
  });

  function tagsOf(e) {
    return attr(e, 'data-tag')
      .split(/[\s,]+/)
      .filter(Boolean);
  }

  register('filter', 'v-filter', function (f) {
    var target = document.getElementById(attr(f, 'for'));
    if (!target) return;
    var items = kids(target);
    var tags = [];
    items.forEach(function (i) {
      tagsOf(i).forEach(function (t) {
        if (tags.indexOf(t) < 0) tags.push(t);
      });
    });
    if (!tags.length) return;
    f.setAttribute('role', 'toolbar');
    f.setAttribute('aria-controls', target.id);
    var chips = [];
    function chip(tag, label) {
      var b = button('v-chip', label);
      b.setAttribute('aria-pressed', 'false');
      b.addEventListener('click', function () {
        pick(tag);
      });
      f.appendChild(b);
      chips.push({ tag: tag, b: b });
    }
    chip('', 'All');
    tags.forEach(function (t) {
      chip(t, t);
    });
    var count = el('span', 'v-chip-count');
    count.setAttribute('aria-live', 'polite');
    f.appendChild(count);
    function pick(tag) {
      chips.forEach(function (c) {
        c.b.setAttribute('aria-pressed', c.tag === tag ? 'true' : 'false');
      });
      var shown = 0;
      items.forEach(function (i) {
        var hit = !tag || tagsOf(i).indexOf(tag) >= 0;
        i.classList.toggle('v-filtered', !hit);
        if (hit) {
          shown++;
          if (chips.picked && V.motion(i) && i.animate) i.animate({ opacity: [0, 1], transform: ['scale(.97)', 'none'] }, { duration: 220, easing: 'ease-out' });
        }
      });
      count.textContent = shown + ' of ' + items.length;
      chips.picked = true;
    }
    pick('');
  });

  /* ---------- Code ---------- */

  /* A small tokenizer: comments, strings, numbers, keywords, types and a
     few language specials. Token classes: c comment, s string, n number,
     k keyword, t type or literal, f function, p property/key/attribute,
     g tag, v variable. */
  var R = {
    slash: /\/\/[^\n]*/,
    block: /\/\*[\s\S]*?\*\//,
    hash: /#[^\n]*/,
    dash: /--[^\n]*/,
    markup: /<!--[\s\S]*?-->/,
    dq: /"(?:\\[\s\S]|[^"\\\n])*"/,
    sq: /'(?:\\[\s\S]|[^'\\\n])*'/,
    bt: /`(?:\\[\s\S]|[^`\\])*`/,
    tq: /"""[\s\S]*?"""|'''[\s\S]*?'''/,
    raw: /r#*"[\s\S]*?"#*/,
    chr: /'(?:\\.|[^'\\\n])'/,
    num: /\b(?:0[xX][\da-fA-F_]+|0[bB][01_]+|\d[\d_]*(?:\.\d[\d_]*)?(?:[eE][+\-]?\d+)?)[a-zA-Z\d_%]*/,
    word: /[A-Za-z_$][\w$]*!?/,
    attr: /#!?\[[^\]\n]*\]/,
    deco: /@[\w.]+/,
    shvar: /\$\{[^}\n]*\}|\$[\w@#?$!*\-]+/,
    jsonkey: /"(?:\\.|[^"\\\n])*"(?=\s*:)/,
    yamlkey: /^[ \t]*(?:- )?[\w.\-]+(?=:(?:[ \t]|$))/,
    tomlsec: /^[ \t]*\[\[?[^\]\n]*\]\]?/,
    tomlkey: /^[ \t]*[\w.\-"]+(?=[ \t]*=)/,
    tag: /<\/?[A-Za-z][\w:\-]*|\/?>/,
    hattr: /[\w:\-]+(?==)/,
    at: /@[\w\-]+/,
    hex: /#[\da-fA-F]{3,8}\b/,
    prop: /[\w\-]+(?=\s*:[^:])/
  };

  function words(s) {
    var o = {};
    s.split(' ').forEach(function (w) {
      o[w] = 1;
    });
    return o;
  }

  var LANGS = {
    rust: {
      rules: [['c', 'slash'], ['c', 'block'], ['s', 'raw'], ['s', 'dq'], ['s', 'chr'], ['p', 'attr'], ['n', 'num'], ['w', 'word']],
      k: words('as async await break const continue crate dyn else enum extern fn for if impl in let loop match mod move mut pub ref return self static struct super trait type unsafe use where while'),
      t: words('true false Self i8 i16 i32 i64 i128 isize u8 u16 u32 u64 u128 usize f32 f64 bool char str String Vec Option Result Box Some None Ok Err'),
      caps: true
    },
    js: {
      rules: [['c', 'slash'], ['c', 'block'], ['s', 'bt'], ['s', 'dq'], ['s', 'sq'], ['n', 'num'], ['w', 'word']],
      k: words('break case catch class const continue debugger default delete do else export extends finally for function if import in instanceof let new of return super switch this throw try typeof var void while with yield async await from as interface type enum implements private public protected readonly static declare namespace abstract'),
      t: words('true false null undefined NaN Infinity string number boolean any unknown never object'),
      caps: true
    },
    python: {
      rules: [['c', 'hash'], ['s', 'tq'], ['s', 'dq'], ['s', 'sq'], ['p', 'deco'], ['n', 'num'], ['w', 'word']],
      k: words('and as assert async await break class continue def del elif else except finally for from global if import in is lambda nonlocal not or pass raise return try while with yield match case'),
      t: words('True False None self cls int str float list dict set tuple bool bytes object'),
      caps: true
    },
    go: {
      rules: [['c', 'slash'], ['c', 'block'], ['s', 'bt'], ['s', 'dq'], ['s', 'chr'], ['n', 'num'], ['w', 'word']],
      k: words('break case chan const continue default defer else fallthrough for func go goto if import interface map package range return select struct switch type var'),
      t: words('true false nil iota int int8 int16 int32 int64 uint uint8 uint16 uint32 uint64 uintptr float32 float64 complex64 complex128 string bool byte rune error any')
    },
    bash: {
      rules: [['v', 'shvar'], ['c', 'hash'], ['s', 'dq'], ['s', 'sq'], ['n', 'num'], ['w', 'word']],
      k: words('if then else elif fi for while until do done case esac in function return local export readonly declare set unset shift exit break continue select time'),
      t: words('echo cd ls cat grep sed awk printf read source sudo git cargo npm npx node python pip docker kubectl curl wget make test true false mkdir rm cp mv chmod tar ssh')
    },
    json: {
      rules: [['p', 'jsonkey'], ['s', 'dq'], ['n', 'num'], ['w', 'word']],
      t: words('true false null')
    },
    toml: {
      rules: [['c', 'hash'], ['g', 'tomlsec'], ['p', 'tomlkey'], ['s', 'tq'], ['s', 'dq'], ['s', 'sq'], ['n', 'num'], ['w', 'word']],
      t: words('true false')
    },
    yaml: {
      rules: [['c', 'hash'], ['p', 'yamlkey'], ['s', 'dq'], ['s', 'sq'], ['n', 'num'], ['w', 'word']],
      t: words('true false null yes no on off True False Null')
    },
    sql: {
      rules: [['c', 'dash'], ['c', 'block'], ['s', 'sq'], ['s', 'dq'], ['n', 'num'], ['w', 'word']],
      k: words('select from where and or not insert into values update set delete create table index view drop alter add column primary key foreign references join left right inner outer full cross on as group by order having limit offset union all distinct case when then else end is null like ilike in between exists returning with begin commit rollback transaction default unique check constraint asc desc if replace cascade'),
      t: words('count sum avg min max coalesce now true false int integer bigint text varchar boolean date timestamp serial numeric json jsonb'),
      nocase: true
    },
    html: {
      rules: [['c', 'markup'], ['g', 'tag'], ['p', 'hattr'], ['s', 'dq'], ['s', 'sq']]
    },
    css: {
      rules: [['c', 'block'], ['k', 'at'], ['s', 'dq'], ['s', 'sq'], ['n', 'hex'], ['p', 'prop'], ['n', 'num'], ['w', 'word']],
      t: words('important inherit initial unset none auto')
    }
  };
  var ALIASES = {
    rs: 'rust', javascript: 'js', jsx: 'js', ts: 'js', typescript: 'js', tsx: 'js', mjs: 'js', cjs: 'js',
    py: 'python', golang: 'go', sh: 'bash', shell: 'bash', zsh: 'bash', console: 'bash', jsonc: 'json',
    yml: 'yaml', xml: 'html', svg: 'html', vue: 'html', scss: 'css', postgres: 'sql', postgresql: 'sql', mysql: 'sql', sqlite: 'sql'
  };

  function langOf(name) {
    name = (name || '').toLowerCase();
    return LANGS[name] ? name : ALIASES[name] || '';
  }

  /* [[class, text], ...] for text in lang (one plain token if unknown). */
  V.tokenize = function (text, lang) {
    var L = LANGS[langOf(lang)];
    if (!L) return [['', text]];
    if (!L.re) {
      L.re = new RegExp(
        L.rules
          .map(function (r) {
            return '(' + R[r[1]].source + ')';
          })
          .join('|'),
        'gm'
      );
    }
    var out = [];
    var re = L.re;
    var last = 0;
    var m;
    re.lastIndex = 0;
    while ((m = re.exec(text))) {
      if (!m[0]) {
        re.lastIndex++;
        continue;
      }
      if (m.index > last) out.push(['', text.slice(last, m.index)]);
      var g = 1;
      while (m[g] == null) g++;
      var cls = L.rules[g - 1][0];
      if (cls === 'w') cls = wordClass(L, m[0], text.charAt(re.lastIndex));
      out.push([cls, m[0]]);
      last = re.lastIndex;
    }
    if (last < text.length) out.push(['', text.slice(last)]);
    return out;
  };

  function wordClass(L, w, next) {
    var key = L.nocase ? w.toLowerCase() : w;
    if (L.k && L.k[key]) return 'k';
    if (L.t && L.t[key]) return 't';
    if (w.charAt(w.length - 1) === '!' || next === '(') return 'f';
    if (L.caps && /^[A-Z][a-z]\w*$/.test(w)) return 't';
    return '';
  }

  /* "3,5-7" -> {3: 1, 5: 1, 6: 1, 7: 1}. */
  function lineSet(spec) {
    var set = {};
    String(spec || '')
      .split(/[\s,]+/)
      .forEach(function (part) {
        var m = /^(\d+)(?:-(\d+))?$/.exec(part);
        if (!m) return;
        var a = +m[1];
        var b = m[2] ? +m[2] : a;
        for (var i = a; i <= b && i - a < 10000; i++) set[i] = 1;
      });
    return set;
  }

  /* Renders tokens into box as one span.v-ln per line. */
  function renderLines(box, tokens, first, marked) {
    box.textContent = '';
    var n = first;
    function newLine() {
      var line = el('span', 'v-ln');
      if (marked[n]) line.classList.add('v-hl');
      n++;
      box.appendChild(line);
      return line;
    }
    var line = newLine();
    tokens.forEach(function (tok) {
      tok[1].split('\n').forEach(function (part, i) {
        if (i > 0) line = newLine();
        if (!part) return;
        line.appendChild(tok[0] ? el('span', 'v-t' + tok[0], part) : document.createTextNode(part));
      });
    });
  }

  function copyText(text, done) {
    function fallback() {
      var ta = el('textarea');
      ta.value = text;
      ta.setAttribute('readonly', '');
      ta.style.position = 'fixed';
      ta.style.opacity = '0';
      document.body.appendChild(ta);
      ta.select();
      var ok = false;
      try {
        ok = document.execCommand('copy');
      } catch (e) {}
      ta.remove();
      done(ok);
    }
    if (navigator.clipboard && navigator.clipboard.writeText) {
      navigator.clipboard.writeText(text).then(function () {
        done(true);
      }, fallback);
    } else {
      fallback();
    }
  }

  function copyButton(getText) {
    var b = button('v-copy');
    var icon = V.icon('copy');
    if (icon) b.appendChild(icon);
    var label = el('span', '', 'Copy');
    b.appendChild(label);
    b.setAttribute('aria-label', 'Copy to clipboard');
    b.addEventListener('click', function () {
      copyText(getText(), function (ok) {
        label.textContent = ok ? 'Copied' : 'Press Ctrl+C';
        b.classList.toggle('v-copied', ok);
        setTimeout(function () {
          label.textContent = 'Copy';
          b.classList.remove('v-copied');
        }, 1600);
      });
    });
    return b;
  }

  var LANG_NAMES = { js: 'JavaScript', ts: 'TypeScript', typescript: 'TypeScript', tsx: 'TSX', jsx: 'JSX', py: 'Python', rs: 'Rust', sh: 'Shell' };

  register('code', 'pre', function (pre) {
    if (pre.closest('v-terminal, v-diff, .v-code')) return;
    var code = pre.querySelector(':scope > code') || pre;
    var m = /(?:^|\s)lang(?:uage)?-([\w+#.\-]+)/.exec((code.className || '') + ' ' + (pre.className || ''));
    var name = m ? m[1] : attr(pre, 'data-lang');
    var text = code.textContent.replace(/\n$/, '');
    var numbered = pre.hasAttribute('data-lines') || code.hasAttribute('data-lines');
    var first = Math.max(1, Math.round(num(attr(pre, 'data-lines') || attr(code, 'data-lines'), 1)));
    var marked = lineSet(attr(pre, 'data-highlight') || attr(code, 'data-highlight'));
    var box = code === pre ? pre : code;
    renderLines(box, V.tokenize(text, name), first, marked);
    box.classList.add('v-code-lines');
    if (numbered) {
      pre.classList.add('v-numbered');
      box.style.counterReset = 'v-ln ' + (first - 1);
    }
    var wrap = el('div', 'v-code');
    var bar = el('div', 'v-code-bar');
    var label = name ? LANG_NAMES[name.toLowerCase()] || name : 'text';
    bar.appendChild(el('span', 'v-code-lang', label));
    bar.appendChild(
      copyButton(function () {
        return text;
      })
    );
    pre.parentNode.insertBefore(wrap, pre);
    wrap.appendChild(bar);
    wrap.appendChild(pre);
  });

  /* The text of a raw-text element, without the blank first and last lines
     and (unless keepIndent) without the indent every line shares. */
  function blockText(e, keepIndent) {
    var lines = e.textContent.replace(/\r\n?/g, '\n').split('\n');
    while (lines.length && !lines[0].trim()) lines.shift();
    while (lines.length && !lines[lines.length - 1].trim()) lines.pop();
    if (!keepIndent) {
      var indent = null;
      lines.forEach(function (l) {
        if (!l.trim()) return;
        var w = /^[ \t]*/.exec(l)[0].length;
        indent = indent == null ? w : Math.min(indent, w);
      });
      if (indent) {
        lines = lines.map(function (l) {
          return l.slice(indent);
        });
      }
    }
    return lines;
  }

  register('diff', 'v-diff', function (d) {
    var lines = blockText(d, true);
    // A whole diff indented in the markup (every line starts with the same
    // whitespace before its +, - or space) is shifted back.
    var ind = /^[ \t]+(?=[+\-@ d])/;
    var lead = lines.length && ind.exec(lines[0]);
    if (
      lead &&
      lines.every(function (l) {
        return !l.trim() || l.indexOf(lead[0]) === 0;
      })
    ) {
      lines = lines.map(function (l) {
        return l.slice(lead[0].length);
      });
    }
    d.textContent = '';
    var body = el('div', 'v-diff-body');
    var oldN = 1;
    var newN = 1;
    var adds = 0;
    var dels = 0;
    var files = [];
    lines.forEach(function (l) {
      var kind = 'ctx';
      var m = /^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@/.exec(l);
      if (m) {
        oldN = +m[1];
        newN = +m[2];
        kind = 'hunk';
      } else if (/^(diff |index |--- |\+\+\+ |new file|deleted file|similarity|rename )/.test(l)) {
        kind = 'meta';
        var f = /^\+\+\+ (?:b\/)?(.+)$/.exec(l) || /^--- (?:a\/)?(.+)$/.exec(l);
        if (f && f[1] !== '/dev/null' && files.indexOf(f[1]) < 0) files.push(f[1]);
      } else if (l.charAt(0) === '+') {
        kind = 'add';
      } else if (l.charAt(0) === '-') {
        kind = 'del';
      } else if (l.charAt(0) === '\\') {
        kind = 'meta';
      }
      if (kind === 'meta') return;
      var row = el('div', 'v-diff-line');
      row.setAttribute('data-kind', kind);
      var a = '';
      var b = '';
      if (kind === 'ctx') {
        a = oldN++;
        b = newN++;
      } else if (kind === 'add') {
        b = newN++;
        adds++;
      } else if (kind === 'del') {
        a = oldN++;
        dels++;
      }
      row.appendChild(el('span', 'v-diff-num', String(a)));
      row.appendChild(el('span', 'v-diff-num', String(b)));
      var sign = kind === 'add' ? '+' : kind === 'del' ? '-' : '';
      row.appendChild(el('span', 'v-diff-sign', sign));
      row.appendChild(el('span', 'v-diff-text', kind === 'hunk' ? l : l.slice(1) || ' '));
      body.appendChild(row);
    });
    var bar = el('div', 'v-diff-bar');
    var ic = V.icon('file');
    if (ic) bar.appendChild(ic);
    bar.appendChild(el('span', 'v-diff-file', files.join(', ') || 'Diff'));
    bar.appendChild(el('span', 'v-diff-adds', '+' + adds));
    bar.appendChild(el('span', 'v-diff-dels', '\u2212' + dels));
    d.appendChild(bar);
    d.appendChild(body);
  });

  register('terminal', 'v-terminal', function (t) {
    var title = takeTitle(t);
    var lines = blockText(t, false);
    t.textContent = '';
    var bar = el('div', 'v-term-bar');
    var dots = el('span', 'v-term-dots');
    dots.setAttribute('aria-hidden', 'true');
    for (var i = 0; i < 3; i++) dots.appendChild(el('span'));
    bar.appendChild(dots);
    bar.appendChild(el('span', 'v-term-title', title || 'Terminal'));
    var commands = [];
    var body = el('pre', 'v-term-body');
    lines.forEach(function (l) {
      var line = el('span', 'v-ln');
      var m = /^(\$|#|>|PS [^>]*>)( .*|)$/.exec(l);
      if (m && l.charAt(0) === '$') {
        line.classList.add('v-term-cmd');
        line.appendChild(el('span', 'v-term-prompt', '$'));
        line.appendChild(document.createTextNode(m[2]));
        commands.push(m[2].trim());
      } else {
        line.classList.add('v-term-out');
        line.textContent = l;
      }
      body.appendChild(line);
    });
    if (commands.length) {
      bar.appendChild(
        copyButton(function () {
          return commands.join('\n');
        })
      );
    }
    t.appendChild(bar);
    t.appendChild(body);
  });

  register('tree', 'v-tree', function (t) {
    t.setAttribute('role', 'tree');
    V.all(t, 'li').forEach(function (li) {
      var sub = null;
      var label = el('span', 'v-tree-label');
      slice.call(li.childNodes).forEach(function (n) {
        if (sub) return;
        if (isTag(n, 'ul') || isTag(n, 'ol')) sub = n;
        else label.appendChild(n);
      });
      var name = label.textContent.trim();
      var folder = !!sub || /\/$/.test(name);
      li.setAttribute('role', 'treeitem');
      li.classList.add(folder ? 'v-folder' : 'v-file');
      var row = folder && sub ? button('v-tree-row') : el('span', 'v-tree-row');
      var icon = el('span', 'v-tree-icon');
      var svg = V.icon(folder ? 'folder-open' : 'file');
      if (svg) icon.appendChild(svg);
      row.appendChild(icon);
      row.appendChild(label);
      li.insertBefore(row, li.firstChild);
      if (sub) {
        sub.setAttribute('role', 'group');
        li.setAttribute('aria-expanded', 'true');
        row.addEventListener('click', function () {
          var open = li.getAttribute('aria-expanded') !== 'true';
          li.setAttribute('aria-expanded', open ? 'true' : 'false');
          icon.textContent = '';
          var s = V.icon(open ? 'folder-open' : 'folder');
          if (s) icon.appendChild(s);
        });
      }
    });
  });

  register('flow', 'v-flow', function (f) {
    var nodes = kids(f).filter(function (k) {
      return isTag(k, 'v-node');
    });
    f.setAttribute('role', 'list');
    nodes.forEach(function (n, i) {
      n.setAttribute('role', 'listitem');
      if (i === 0) return;
      var arrow = el('span', 'v-flow-arrow');
      arrow.setAttribute('aria-hidden', 'true');
      arrow.style.setProperty('--v-i', String(i - 1));
      f.insertBefore(arrow, n);
    });
    // An arrow left at the end of a row (its node wrapped) is hidden.
    function wrapped() {
      var row = getComputedStyle(f).flexDirection === 'row';
      V.all(f, '.v-flow-arrow').forEach(function (a) {
        if (!row) return a.classList.remove('v-wrapped');
        var next = a.nextElementSibling;
        a.classList.toggle('v-wrapped', !!next && next.offsetTop > a.offsetTop + a.offsetHeight);
      });
    }
    wrapped();
    window.addEventListener('resize', wrapped);
    if (!V.motion(f)) return;
    f.classList.add('v-draw');
    visible(f, function () {
      f.classList.add('v-drawn');
    });
  });

  register('node', 'v-node', function (n) {
    var title = takeTitle(n);
    var chip = iconChip(n);
    var body = moveKids(n, el('span', title ? 'v-node-caption' : 'v-node-title'));
    if (chip) n.appendChild(chip);
    var text = el('span', 'v-node-text');
    if (title) text.appendChild(el('span', 'v-node-title', title));
    if (body.textContent.trim() || body.children.length) text.appendChild(body);
    n.appendChild(text);
  });
})();
