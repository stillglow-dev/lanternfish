// lanternfish web UI: keyboard shortcuts, line selection on the file view,
// Copy buttons and back/forward-cache reload. Makes no network request.
// Reads dataset/textContent/getAttribute and one localStorage key
// ("lf-keys", the shortcut switch) only, and writes classList, attributes,
// the hidden property, that localStorage key, history.replaceState, the
// textContent of a button and of the citation's line-number and permalink
// spans, and the clipboard (navigator.clipboard.writeText); never writes
// markup (no HTML sinks; a test greps for them).
(function () {
  "use strict";
  // A page restored from the back/forward cache may belong to a session
  // that has ended: fetch it again (design web-ui.md section 6.4).
  window.addEventListener("pageshow", function (e) {
    if (e.persisted) {
      window.location.reload();
    }
  });

  function typing(el) {
    if (!el) {
      return false;
    }
    var t = el.tagName;
    return t === "INPUT" || t === "TEXTAREA" || t === "SELECT" || el.isContentEditable;
  }

  function groups() {
    // Search result groups, and the rows of the repository list and the
    // directory view.
    // Rows inside a closed <details> (on /symbol) are skipped.
    return Array.prototype.slice
      .call(document.querySelectorAll(".g, tr.r"))
      .filter(function (g) {
        return g.getClientRects().length > 0;
      });
  }

  function move(step) {
    var gs = groups();
    if (gs.length === 0) {
      return;
    }
    var i = gs.indexOf(document.activeElement);
    var next = i < 0 ? (step > 0 ? 0 : gs.length - 1) : i + step;
    if (next < 0 || next >= gs.length) {
      return;
    }
    gs[next].focus();
    gs[next].scrollIntoView({ block: "nearest" });
  }

  // File view: click a line number to select the line, shift-click to
  // extend the range. The address bar and the permalink follow, with the
  // server-read `lines` parameter and the `#L<n>` fragment.
  var table = document.querySelector("table.file");
  var perma = document.getElementById("permalink");
  var citeLines = document.querySelector("#cite .cite-lines");
  var citeUrl = document.querySelector("#cite .cite-url");
  var cite = document.getElementById("cite");
  var citeCopy = document.querySelector("button.copy[data-copy='cite']");
  var anchor = null;

  function rowsOf() {
    return Array.prototype.slice.call(table.querySelectorAll("tr[id^='L']"));
  }

  function select(a, b) {
    var lo = Math.min(a, b);
    var hi = Math.max(a, b);
    rowsOf().forEach(function (tr) {
      var n = parseInt(tr.id.slice(1), 10);
      var on = n >= lo && n <= hi;
      tr.classList.toggle("sel", on);
      tr.classList.remove("old");
    });
    var lines = lo === hi ? String(lo) : lo + "-" + hi;
    var url = table.dataset.base + "&lines=" + lines + "#L" + lo;
    history.replaceState(null, "", url);
    if (perma && perma.dataset.base) {
      perma.setAttribute("href", perma.dataset.base + "&lines=" + lines + "#L" + lo);
      // The citation (design section 17.5): only the two numbers and the
      // permalink, which is ASCII; the origin is the configured one.
      if (citeLines) {
        citeLines.textContent = ":L" + lo + (hi !== lo ? "-L" + hi : "");
      }
      if (citeUrl && cite.dataset.origin) {
        citeUrl.textContent = cite.dataset.origin + perma.getAttribute("href");
      }
      // The citation changed: its button no longer says "Copied".
      if (citeCopy) {
        citeCopy.textContent = "Copy citation";
      }
    }
  }

  // Keyboard (web UI LOW B7): the line numbers are one
  // tab stop (a roving tabindex, set here, so the page without script is
  // unchanged), at the selected line or the first one. On a focused line
  // number: ArrowDown/ArrowUp move, Shift+Arrow extends the selection from
  // the anchor, Enter or Space selects, Shift+Enter or Shift+Space extends.
  function links() {
    return Array.prototype.slice.call(table.querySelectorAll("th a"));
  }

  function rove(a) {
    links().forEach(function (x) {
      x.setAttribute("tabindex", x === a ? "0" : "-1");
    });
  }

  function lineOf(a) {
    var n = parseInt(a.textContent, 10);
    return n > 0 ? n : null;
  }

  function pick(n, extend) {
    if (extend && anchor !== null) {
      select(anchor, n);
    } else {
      anchor = n;
      select(n, n);
    }
  }

  if (table && table.dataset.base) {
    var ls = links();
    if (ls.length) {
      var first = table.querySelector("tr.sel th a") || ls[0];
      rove(first);
    }
    table.addEventListener("click", function (e) {
      var a = e.target.closest("th a");
      if (!a || e.ctrlKey || e.metaKey || e.altKey || e.button !== 0) {
        return;
      }
      var n = lineOf(a);
      if (n === null) {
        return;
      }
      e.preventDefault();
      rove(a);
      pick(n, e.shiftKey);
    });
    table.addEventListener("keydown", function (e) {
      var a = e.target.closest("th a");
      if (!a || e.ctrlKey || e.metaKey || e.altKey) {
        return;
      }
      var n = lineOf(a);
      if (n === null) {
        return;
      }
      if (e.key === "ArrowDown" || e.key === "ArrowUp") {
        e.preventDefault();
        var all = links();
        var i = all.indexOf(a) + (e.key === "ArrowDown" ? 1 : -1);
        if (i < 0 || i >= all.length) {
          return;
        }
        var to = all[i];
        rove(to);
        to.focus();
        var m = lineOf(to);
        if (e.shiftKey && m !== null) {
          if (anchor === null) {
            anchor = n;
          }
          select(anchor, m);
        }
      } else if (e.key === "Enter" || e.key === " ") {
        // No native click (it would run the click handler a second time),
        // no new window on Shift+Enter, no page scroll on Space.
        e.preventDefault();
        pick(n, e.shiftKey);
      }
    });
  }

  // Single-key shortcuts can be turned off (WCAG 2.1.4; design web-ui.md
  // section 18). The footer switch is hidden in the HTML and shown here on
  // signed-in pages; its two buttons swap, so no label is rewritten. The
  // choice is kept in localStorage, read in a try: storage may be refused,
  // and then the keys stay on and the switch works for this page only.
  var keysOff = false;
  try {
    keysOff = window.localStorage.getItem("lf-keys") === "off";
  } catch (err) {
    keysOff = false;
  }
  var keysBox = document.getElementById("keys");
  var keysOffBtn = document.getElementById("keys-off");
  var keysOnBtn = document.getElementById("keys-on");
  function setKeys(off) {
    keysOff = off;
    keysOffBtn.hidden = off;
    keysOnBtn.hidden = !off;
    try {
      window.localStorage.setItem("lf-keys", off ? "off" : "on");
    } catch (err) {
      // Not kept; the switch still holds for this page.
    }
  }
  if (keysBox && keysOffBtn && keysOnBtn && document.querySelector("nav.nav")) {
    keysBox.hidden = false;
    keysOffBtn.hidden = keysOff;
    keysOnBtn.hidden = !keysOff;
    keysOffBtn.addEventListener("click", function () {
      setKeys(true);
      keysOnBtn.focus();
    });
    keysOnBtn.addEventListener("click", function () {
      setKeys(false);
      keysOffBtn.focus();
    });
  }

  document.addEventListener("keydown", function (e) {
    if (e.ctrlKey || e.metaKey || e.altKey) {
      return;
    }
    var q = document.getElementById("q");
    if (typing(document.activeElement)) {
      if (e.key === "Escape") {
        document.activeElement.blur();
      }
      return;
    }
    if (keysOff) {
      return;
    }
    switch (e.key) {
      case "/":
        if (q) {
          e.preventDefault();
          q.focus();
          q.select();
        }
        break;
      case "j":
      case "ArrowDown":
        if (groups().length) {
          e.preventDefault();
          move(1);
        }
        break;
      case "k":
      case "ArrowUp":
        if (groups().length) {
          e.preventDefault();
          move(-1);
        }
        break;
      case "t":
        // The file finder (design web-ui.md section 17.6): on /find focus
        // its box; on /tree and /file follow "Find a file in this
        // repository"; elsewhere the header's "Find file" link.
        var fq = document.getElementById("fq");
        var fl = document.getElementById("findhere") || document.getElementById("nav-find");
        if (fq) {
          e.preventDefault();
          fq.focus();
          fq.select();
        } else if (fl) {
          e.preventDefault();
          fl.click();
        }
        break;
      case "l":
        // Go to line (file view): focus the box; without script the form
        // is there.
        var jb = document.getElementById("jump");
        if (jb) {
          e.preventDefault();
          jb.focus();
          jb.select();
        }
        break;
      case "y":
        // As on GitHub: switch the address bar to the commit-pinned
        // permalink of this view.
        if (perma) {
          e.preventDefault();
          history.replaceState(null, "", perma.getAttribute("href") + window.location.hash);
        }
        break;
      case "o":
      case "Enter":
        var g = document.activeElement;
        if (g && (g.classList.contains("g") || g.classList.contains("r"))) {
          // A result group opens its file; a row opens its first link.
          var a = g.querySelector(".gh a:not(.repo):not(.dirlink)") || g.querySelector("a[href]");
          if (a) {
            e.preventDefault();
            a.click();
          }
        }
        break;
    }
  });

  // Copy buttons (design section 17.5): hidden in the HTML, shown here, so
  // a page without script has no dead button and its text is selectable.
  // Without the clipboard API (outside a secure context) the text is
  // selected for the person to copy.
  Array.prototype.forEach.call(document.querySelectorAll("button.copy"), function (b) {
    var src = document.getElementById(b.dataset.copy);
    if (!src) {
      return;
    }
    b.hidden = false;
    b.addEventListener("click", function () {
      function manual() {
        window.getSelection().selectAllChildren(src);
        b.textContent = "Now press Ctrl+C (\u2318C on a Mac)";
      }
      if (navigator.clipboard && navigator.clipboard.writeText) {
        navigator.clipboard.writeText(src.textContent).then(function () {
          b.textContent = "Copied";
        }, manual);
      } else {
        manual();
      }
    });
  });

  // File view: the "Symbols (N)" control, and an #outline address, open
  // the outline (a closed <details>; without JavaScript the browser's own
  // fragment handling applies).
  var outline = document.getElementById("outline");
  function openOutline() {
    if (outline && window.location.hash === "#outline") {
      outline.open = true;
    }
  }
  window.addEventListener("hashchange", openOutline);
  openOutline();
  var symctl = document.querySelector("a.symctl");
  if (symctl && outline) {
    symctl.addEventListener("click", function () {
      outline.open = true;
    });
  }
})();
