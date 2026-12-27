/* Bloodgres site: shared interactions.
 * Parallax dot field, scroll progress rail, scroll reveals, tabs, filters, copy buttons,
 * count-up numbers, dot-matrix benchmark bars and the guides table of contents.
 * Every page works without this file; it only adds motion and convenience. No dependencies.
 */
(function () {
  "use strict";

  var doc = document;
  var root = doc.documentElement;
  var motionQuery = window.matchMedia ? window.matchMedia("(prefers-reduced-motion: reduce)") : null;

  function reduced() {
    return !!(motionQuery && motionQuery.matches);
  }

  function all(selector, scope) {
    return Array.prototype.slice.call((scope || doc).querySelectorAll(selector));
  }

  // -------------------------------------------------------------------
  // Scroll: parallax dot field, progress rail, table of contents
  // -------------------------------------------------------------------

  var layers = all(".p-layer[data-speed]");
  var railFill = doc.getElementById("rail-fill");
  var railPct = doc.getElementById("rail-pct");
  var railLabel = doc.getElementById("rail-label");
  var railSections = all("[data-rail]");
  var pageName = doc.body.getAttribute("data-page") || "";
  var tocLinks = all(".toc a[href^='#']");
  var tocPips = all(".toc-progress i");
  var tocTargets = tocLinks
    .map(function (link) { return doc.getElementById(link.getAttribute("href").slice(1)); })
    .filter(Boolean);

  function topbarHeight() {
    var bar = doc.querySelector(".topbar");
    return bar ? bar.offsetHeight : 0;
  }

  function onScroll() {
    var y = window.scrollY || root.scrollTop || 0;
    var max = Math.max(1, root.scrollHeight - window.innerHeight);
    var progress = Math.min(1, Math.max(0, y / max));

    // Each layer moves by its own speed, modulo its tile, so it never leaves inset: 0.
    if (!reduced()) {
      for (var i = 0; i < layers.length; i++) {
        var speed = parseFloat(layers[i].getAttribute("data-speed"));
        var tile = parseFloat(layers[i].getAttribute("data-tile"));
        var offset = tile ? -((y * speed) % tile) : Math.sin(y / 900) * 70 * speed;
        layers[i].style.setProperty("--py", offset.toFixed(1) + "px");
      }
    }

    if (railFill) railFill.style.width = (progress * 100).toFixed(1) + "%";
    if (railPct) railPct.textContent = String(Math.round(progress * 100)).padStart(3, "0") + "%";

    var line = topbarHeight() + 60;
    if (railLabel && railSections.length) {
      var current = "";
      for (var s = 0; s < railSections.length; s++) {
        if (railSections[s].getBoundingClientRect().top <= line) current = railSections[s].getAttribute("data-rail");
      }
      var text = current ? pageName + " / " + current : pageName;
      if (railLabel.textContent !== text) railLabel.textContent = text;
    }

    if (tocTargets.length) {
      var active = 0;
      for (var t = 0; t < tocTargets.length; t++) {
        if (tocTargets[t].getBoundingClientRect().top <= line) active = t;
      }
      for (var k = 0; k < tocLinks.length; k++) {
        var on = k === active;
        tocLinks[k].classList.toggle("is-active", on);
        if (on) tocLinks[k].setAttribute("aria-current", "true");
        else tocLinks[k].removeAttribute("aria-current");
        if (tocPips[k]) tocPips[k].classList.toggle("on", k <= active);
      }
    }
  }

  var scrollQueued = false;
  function queueScroll() {
    if (scrollQueued) return;
    scrollQueued = true;
    requestAnimationFrame(function () {
      scrollQueued = false;
      onScroll();
    });
  }
  window.addEventListener("scroll", queueScroll, { passive: true });
  window.addEventListener("resize", queueScroll);
  onScroll();

  // Keep the current page visible in the navigation when it scrolls sideways on small screens.
  var currentNav = doc.querySelector(".nav-link[aria-current='page']");
  var nav = doc.querySelector(".nav");
  if (currentNav && nav && nav.scrollWidth > nav.clientWidth) {
    nav.scrollLeft = Math.max(0, currentNav.offsetLeft - 16);
  }

  // -------------------------------------------------------------------
  // Scroll reveals
  // -------------------------------------------------------------------

  var revealables = all("[data-reveal]");
  all("[data-stagger]").forEach(function (group) {
    Array.prototype.forEach.call(group.children, function (child, index) {
      child.style.setProperty("--n", String(Math.min(index, 12)));
    });
  });

  function reveal(el) {
    if (el.classList.contains("in-view")) return;
    el.classList.add("in-view");
    startBars(el);
    startCounts(el);
    setTimeout(function () { el.classList.add("settled"); }, 1400);
  }

  if (window.IntersectionObserver && !reduced()) {
    var revealObserver = new IntersectionObserver(
      function (entries) {
        entries.forEach(function (entry) {
          if (!entry.isIntersecting) return;
          reveal(entry.target);
          revealObserver.unobserve(entry.target);
        });
      },
      { rootMargin: "0px 0px -8% 0px", threshold: 0.06 }
    );
    revealables.forEach(function (el) { revealObserver.observe(el); });
  } else {
    revealables.forEach(reveal);
  }

  // -------------------------------------------------------------------
  // Panel spotlight that follows the pointer
  // -------------------------------------------------------------------

  doc.addEventListener(
    "pointermove",
    function (ev) {
      var panel = ev.target && ev.target.closest ? ev.target.closest(".panel") : null;
      if (!panel) return;
      var rect = panel.getBoundingClientRect();
      panel.style.setProperty("--mx", (((ev.clientX - rect.left) / rect.width) * 100).toFixed(1) + "%");
      panel.style.setProperty("--my", (((ev.clientY - rect.top) / rect.height) * 100).toFixed(1) + "%");
    },
    { passive: true }
  );

  // -------------------------------------------------------------------
  // Tabs
  // -------------------------------------------------------------------

  function swapIn(el) {
    el.classList.remove("swap-in");
    void el.offsetWidth;
    el.classList.add("swap-in");
  }

  all("[data-tabs]").forEach(function (group) {
    var tabs = all("[role='tab']", group);
    function select(tab, focus) {
      tabs.forEach(function (other) {
        var on = other === tab;
        other.setAttribute("aria-selected", on ? "true" : "false");
        other.tabIndex = on ? 0 : -1;
        var panel = doc.getElementById(other.getAttribute("aria-controls"));
        if (!panel) return;
        panel.hidden = !on;
        if (on) {
          swapIn(panel);
          startBars(panel);
        }
      });
      if (focus) tab.focus();
    }
    tabs.forEach(function (tab, index) {
      tab.addEventListener("click", function () { select(tab, false); });
      tab.addEventListener("keydown", function (ev) {
        var next = -1;
        if (ev.key === "ArrowRight" || ev.key === "ArrowDown") next = (index + 1) % tabs.length;
        else if (ev.key === "ArrowLeft" || ev.key === "ArrowUp") next = (index - 1 + tabs.length) % tabs.length;
        else if (ev.key === "Home") next = 0;
        else if (ev.key === "End") next = tabs.length - 1;
        if (next < 0) return;
        ev.preventDefault();
        select(tabs[next], true);
      });
    });
    // Without JavaScript every panel stays readable; with it, only the selected one shows.
    tabs.forEach(function (tab) {
      var on = tab.getAttribute("aria-selected") === "true";
      tab.tabIndex = on ? 0 : -1;
      var panel = doc.getElementById(tab.getAttribute("aria-controls"));
      if (panel) panel.hidden = !on;
    });
    group.classList.add("tabs-ready");
  });

  // -------------------------------------------------------------------
  // Category filters (examples and roadmap)
  // -------------------------------------------------------------------

  all("[data-filter-group]").forEach(function (group) {
    var name = group.getAttribute("data-filter-group");
    var buttons = all("button[data-filter]", group);
    var items = all("[data-filter-target='" + name + "'] [data-cat]");
    var counter = doc.querySelector("[data-filter-count='" + name + "']");

    function apply(filter) {
      var shown = 0;
      items.forEach(function (item) {
        var match = filter === "all" || item.getAttribute("data-cat").split(" ").indexOf(filter) >= 0;
        item.hidden = !match;
        if (match) {
          shown++;
          item.classList.add("in-view");
          swapIn(item);
        }
      });
      buttons.forEach(function (button) {
        button.setAttribute("aria-pressed", button.getAttribute("data-filter") === filter ? "true" : "false");
      });
      if (counter) {
        counter.textContent = "SHOWING " + String(shown).padStart(2, "0") + " / " + String(items.length).padStart(2, "0");
      }
      queueScroll();
    }

    function run(filter) {
      if (doc.startViewTransition && !reduced()) doc.startViewTransition(function () { apply(filter); });
      else apply(filter);
    }

    buttons.forEach(function (button) {
      button.addEventListener("click", function () { run(button.getAttribute("data-filter")); });
    });

    // A link to an item that the current filter hides clears the filter first.
    function revealHashTarget() {
      var id = decodeURIComponent(location.hash.slice(1));
      var target = id ? doc.getElementById(id) : null;
      if (!target || items.indexOf(target) < 0 || !target.hidden) return;
      apply("all");
      target.scrollIntoView();
    }
    window.addEventListener("hashchange", revealHashTarget);
  });

  // -------------------------------------------------------------------
  // Copy to clipboard
  // -------------------------------------------------------------------

  var live = doc.createElement("div");
  live.className = "sr-only";
  live.setAttribute("aria-live", "polite");
  doc.body.appendChild(live);

  function copyText(text) {
    if (navigator.clipboard && window.isSecureContext) return navigator.clipboard.writeText(text);
    return new Promise(function (resolve, reject) {
      var area = doc.createElement("textarea");
      area.value = text;
      area.setAttribute("readonly", "");
      area.style.position = "fixed";
      area.style.top = "-1000px";
      doc.body.appendChild(area);
      area.select();
      var ok = false;
      try { ok = doc.execCommand("copy"); } catch (err) { ok = false; }
      doc.body.removeChild(area);
      if (ok) resolve(); else reject(new Error("copy failed"));
    });
  }

  doc.addEventListener("click", function (ev) {
    var button = ev.target && ev.target.closest ? ev.target.closest("[data-copy]") : null;
    if (!button) return;
    var from = button.getAttribute("data-copy-from");
    var card = from ? null : button.closest(".code-card");
    var code = from ? doc.getElementById(from) : card ? card.querySelector("pre code") : null;
    var label = button.querySelector(".copy-label");
    if (!code || !label) return;
    var idle = button._idle || (button._idle = label.textContent);
    function flash(text, ok) {
      label.textContent = text;
      button.classList.toggle("is-copied", ok);
      live.textContent = ok ? "Copied to the clipboard" : "Copy failed. Select the code and copy it manually.";
      clearTimeout(button._reset);
      button._reset = setTimeout(function () {
        label.textContent = idle;
        button.classList.remove("is-copied");
      }, 1700);
    }
    copyText(from ? code.value : code.textContent).then(
      function () { flash("COPIED", true); },
      function () { flash("FAILED", false); }
    );
  });

  // -------------------------------------------------------------------
  // Count-up numbers
  // -------------------------------------------------------------------

  function startCounts(scope) {
    if (reduced()) return;
    all("[data-count]", scope).forEach(function (el) {
      if (el._counted) return;
      el._counted = true;
      var target = parseFloat(el.getAttribute("data-count"));
      var decimals = parseInt(el.getAttribute("data-dec") || "0", 10);
      var started = 0;
      function tick(now) {
        if (!started) started = now;
        var u = Math.min(1, (now - started) / 1100);
        var eased = 1 - Math.pow(1 - u, 4);
        el.textContent = (target * eased).toFixed(decimals);
        if (u < 1) requestAnimationFrame(tick);
        else el.textContent = target.toFixed(decimals);
      }
      requestAnimationFrame(tick);
    });
  }

  // -------------------------------------------------------------------
  // Dot-matrix benchmark bars
  // -------------------------------------------------------------------

  var BAR_DOTS = 44;

  all(".bar-dots[data-fill]").forEach(function (track) {
    var html = "";
    for (var i = 0; i < BAR_DOTS; i++) html += "<i></i>";
    track.innerHTML = html;
  });

  function startBars(scope) {
    all(".bar-dots[data-fill]", scope).forEach(function (track) {
      if (track.offsetParent === null) return;
      var fill = Math.max(0, Math.min(1, parseFloat(track.getAttribute("data-fill"))));
      var lit = Math.max(1, Math.round(fill * BAR_DOTS));
      var dots = track.children;
      for (var i = 0; i < dots.length; i++) {
        dots[i].classList.remove("on");
        dots[i].style.transitionDelay = reduced() ? "0s" : i * 14 + "ms";
      }
      // Two frames, so the browser paints the empty track before it fills.
      requestAnimationFrame(function () {
        requestAnimationFrame(function () {
          for (var j = 0; j < lit && j < dots.length; j++) dots[j].classList.add("on");
        });
      });
    });
  }

  // Anything already on screen when the page loads.
  revealables.forEach(function (el) {
    if (el.classList.contains("in-view")) {
      startBars(el);
      startCounts(el);
    }
  });
})();
