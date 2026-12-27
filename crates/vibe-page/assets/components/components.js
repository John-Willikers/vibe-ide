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
        .replace(/[^\wÀ-￿]+/g, '-')
        .replace(/^-+|-+$/g, '')
        .slice(0, 60) || 'section';
    var id = base;
    for (var n = 2; document.getElementById(id); n++) id = base + '-' + n;
    return id;
  };

  var ICONS = {};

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
})();
