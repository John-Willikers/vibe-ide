/* Vibe page kit, motion module: scroll reveal, staggered children, the
 * shared one-time trigger and the back-to-top button.
 *
 * Adds to window.Vibe:
 *   onVisible(el, fn)   calls fn(el) once, the first time el scrolls into
 *                       view; right away when motion is off (reduced
 *                       motion, <v-page motion="none">) or there is no
 *                       IntersectionObserver. Components and charts start
 *                       their one-time animations (count-up, fills, line
 *                       drawing) through it.
 *
 * Nothing is ever hidden unless it is about to animate in, and only
 * transform and opacity move. Observers let go of each element once its
 * animation has played and disconnect when nothing is left to watch. */
(function () {
  'use strict';

  var V = window.Vibe;
  if (!V || typeof V.register !== 'function') return;

  /* ---------- Vibe.onVisible ---------- */

  var waiting = []; // [{el, fn}]
  var observer = null;

  function fire(entry) {
    try {
      entry.fn(entry.el);
    } catch (err) {
      if (window.console) console.error('[vibe] onVisible:', err);
    }
  }

  function watcher() {
    if (observer) return observer;
    observer = new IntersectionObserver(
      function (entries) {
        entries.forEach(function (e) {
          if (!e.isIntersecting) return;
          observer.unobserve(e.target);
          var hits = waiting.filter(function (w) {
            return w.el === e.target;
          });
          waiting = waiting.filter(function (w) {
            return w.el !== e.target;
          });
          hits.forEach(fire);
        });
        if (!waiting.length) {
          observer.disconnect();
          observer = null;
        }
      },
      // Any part inside the window. No negative margin: a block in such a
      // strip at the bottom of a page that can't scroll further would never
      // fire and stay hidden. (A ratio threshold would never fire for
      // blocks taller than the window.)
      { rootMargin: '0px', threshold: 0 }
    );
    return observer;
  }

  V.onVisible = function (el, fn) {
    var entry = { el: el, fn: fn };
    if (!el || !window.IntersectionObserver || !V.motion(el)) return fire(entry);
    waiting.push(entry);
    watcher().observe(el);
  };

  /* Everything still waiting plays at once (for printing). */
  function flush() {
    var all = waiting;
    waiting = [];
    if (observer) {
      observer.disconnect();
      observer = null;
    }
    all.forEach(fire);
  }
  window.addEventListener('beforeprint', flush);

  /* Belt and braces: whatever is still waiting plays once the page can't
     scroll any further (it fits the window, or we are at the bottom). */
  function atEnd() {
    var doc = document.documentElement;
    return window.innerHeight + window.pageYOffset >= doc.scrollHeight - 2;
  }
  function flushAtEnd() {
    if (waiting.length && atEnd()) flush();
  }
  window.addEventListener('load', function () {
    setTimeout(flushAtEnd, 400);
  });
  window.addEventListener('scroll', flushAtEnd, { passive: true });
  window.addEventListener('resize', flushAtEnd);

  /* ---------- Reveal and stagger ---------- */

  var STAGGER = 'v-grid, v-stats, v-timeline, v-steps';
  var SKIP = /^(V-TOC|SCRIPT|STYLE|TEMPLATE)$/;
  var DELAY = 70; // ms between staggered children
  var MAX_DELAY = 560;

  /* Removes the reveal classes once the element has settled, so no
     transform is left behind (it would break sticky and fixed children). */
  function settle(el, classes, ms) {
    setTimeout(function () {
      classes.forEach(function (c) {
        el.classList.remove(c);
      });
    }, ms);
  }

  function reveal(el) {
    if (!V.once(el, 'reveal') || SKIP.test(el.tagName) || !V.motion(el)) return;
    el.classList.add('v-reveal');
    V.onVisible(el, function () {
      el.classList.add('v-in');
      settle(el, ['v-reveal', 'v-in'], 900);
    });
  }

  function stagger(box) {
    if (!V.once(box, 'stagger') || !V.motion(box)) return;
    var items = Array.prototype.slice.call(box.children);
    if (items.length < 2) return;
    items.forEach(function (c, i) {
      c.style.setProperty('--v-delay', Math.min(i * DELAY, MAX_DELAY) + 'ms');
    });
    box.classList.add('v-stagger');
    V.onVisible(box, function () {
      box.classList.add('v-in');
      settle(box, ['v-stagger', 'v-in'], 900 + Math.min(items.length * DELAY, MAX_DELAY));
    });
  }

  /* Top-level blocks: the page's children, or the children of a v-page
     that wraps the whole fragment. */
  function blocks() {
    var main = document.querySelector('main.v-page');
    if (!main) return [];
    var kids = Array.prototype.slice.call(main.children);
    if (kids.length === 1 && kids[0].tagName === 'V-PAGE') kids = Array.prototype.slice.call(kids[0].children);
    return kids;
  }

  function setUp(root) {
    if (!root || root === document) blocks().forEach(reveal);
    V.all(root && root !== document ? root : document, STAGGER).forEach(stagger);
  }

  // Mark the blocks right away (this script runs after the content, before
  // the first paint in practice), so nothing flashes before it fades in.
  setUp(document);
  V.register('motion:reveal', setUp);

  /* ---------- Back to top ---------- */

  V.register('motion:top', function (root) {
    if (root && root !== document) return;
    if (document.querySelector('.v-to-top')) return;
    var b = document.createElement('button');
    b.type = 'button';
    b.className = 'v-to-top';
    b.setAttribute('aria-label', 'Back to top');
    b.textContent = '↑';
    b.hidden = true;
    document.body.appendChild(b);
    b.addEventListener('click', function () {
      window.scrollTo({ top: 0, behavior: V.motion() ? 'smooth' : 'auto' });
    });
    var queued = false;
    function update() {
      queued = false;
      var doc = document.documentElement;
      var long = doc.scrollHeight > window.innerHeight * 2.5;
      var show = long && window.pageYOffset > window.innerHeight;
      if (b.hidden === show) {
        b.hidden = !show;
        b.classList.toggle('v-show', show);
      }
    }
    window.addEventListener(
      'scroll',
      function () {
        if (queued) return;
        queued = true;
        (window.requestAnimationFrame || setTimeout)(update);
      },
      { passive: true }
    );
    update();
  });
})();
