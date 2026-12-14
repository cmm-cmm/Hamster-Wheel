// Hamster Wheel website — progressive enhancement:
// OS-aware install tabs, config tabs, architecture inspector, copy buttons,
// hash-preserving EN/VI switching, and optional light/dark theme override.
(function () {
  "use strict";
  var root = document.documentElement;
  root.classList.remove("no-js");
  root.classList.add("js");

  // Optional saved theme override (defaults to system / dark via CSS)
  var savedTheme = null;
  try { savedTheme = localStorage.getItem("hw-theme"); } catch (_) {}
  if (savedTheme === "dark" || savedTheme === "light") {
    root.setAttribute("data-theme", savedTheme);
  }

  var themeBtn = document.getElementById("themeToggle");
  if (themeBtn) {
    themeBtn.addEventListener("click", function () {
      var cur = root.getAttribute("data-theme");
      if (!cur) {
        cur = window.matchMedia && window.matchMedia("(prefers-color-scheme: light)").matches ? "light" : "dark";
      }
      var next = cur === "dark" ? "light" : "dark";
      root.setAttribute("data-theme", next);
      try { localStorage.setItem("hw-theme", next); } catch (_) {}
    });
  }

  // Generic accessible tab controller (used for Install, Config, and Architecture)
  function initTabs(container, defaultHash, syncUrlHash) {
    if (!container) return null;
    var tabs = Array.prototype.slice.call(container.querySelectorAll("[role=tab]"));
    if (!tabs.length) return null;

    var select = function (tab, focus) {
      tabs.forEach(function (other) {
        var on = other === tab;
        other.setAttribute("aria-selected", on ? "true" : "false");
        other.tabIndex = on ? 0 : -1;
        var panel = document.getElementById(other.getAttribute("aria-controls"));
        if (panel) panel.hidden = !on;
      });
      if (focus) tab.focus();
    };

    tabs.forEach(function (tab, index) {
      tab.addEventListener("click", function () {
        select(tab, false);
        if (syncUrlHash && tab.dataset.hash && history.replaceState) {
          history.replaceState(null, "", "#" + tab.dataset.hash);
        }
      });
      tab.addEventListener("keydown", function (event) {
        var next = null;
        if (event.key === "ArrowRight" || event.key === "ArrowDown") next = tabs[(index + 1) % tabs.length];
        else if (event.key === "ArrowLeft" || event.key === "ArrowUp") next = tabs[(index - 1 + tabs.length) % tabs.length];
        else if (event.key === "Home") next = tabs[0];
        else if (event.key === "End") next = tabs[tabs.length - 1];
        if (next) { event.preventDefault(); select(next, true); }
      });
    });

    var byHash = function (hash) {
      for (var i = 0; i < tabs.length; i++) {
        if (tabs[i].dataset.hash === hash) return tabs[i];
      }
      return null;
    };

    var wanted = (syncUrlHash && byHash(location.hash.slice(1))) || (defaultHash && byHash(defaultHash)) || tabs[0];
    select(wanted, false);
    return { select: select, byHash: byHash };
  }

  // Detect OS to default the Install tab and direct Hero download button
  var platform = ((navigator.userAgentData && navigator.userAgentData.platform) || navigator.platform || navigator.userAgent || "").toLowerCase();
  var isWin = /win/.test(platform);
  var isLinux = !/mac|iphone|ipad|android/.test(platform) && /linux|x11/.test(platform);
  var defaultInstall = isWin ? "install-windows" : (isLinux ? "install-deb" : "install-docker");

  var heroDl = document.getElementById("heroDownloadBtn");
  if (heroDl && isLinux) {
    var isVi = document.documentElement.lang === "vi";
    heroDl.href = "https://github.com/cmm-cmm/Hamster-Wheel/releases/download/v0.9.1/hamster-wheel_0.9.1-1_amd64.deb";
    var span = heroDl.querySelector("span");
    if (span) {
      span.innerHTML = (isVi ? "Tải cho Linux (.deb)" : "Download for Linux (.deb)") +
        "<small>v0.9.1 · Debian/Ubuntu x64 · 3.4 MB</small>";
    }
  }

  var installCtrl = initTabs(document.querySelector("[data-tabs='install']"), defaultInstall, true);
  initTabs(document.querySelector("[data-tabs='config']"), "cfg-tls", false);
  initTabs(document.querySelector("[data-tabs='arch']"), "arch-edge", false);

  // Links pointing directly to an install tab (#install-windows, #install-docker, ...)
  if (installCtrl) {
    document.addEventListener("click", function (event) {
      var link = event.target.closest && event.target.closest("a[href^='#install-']");
      var tab = link && installCtrl.byHash(link.getAttribute("href").slice(1));
      if (tab) installCtrl.select(tab, false);
    });
  }

  // Preserve current section/tab hash when switching between EN (/) and VI (/vi/)
  Array.prototype.forEach.call(document.querySelectorAll(".lang a, a[hreflang]"), function (link) {
    link.addEventListener("click", function () {
      var hash = location.hash;
      var installEl = document.getElementById("install");
      var selected = document.querySelector("[data-tabs='install'] [role=tab][aria-selected=true]");
      if ((!hash || hash === "#install") && selected && installEl && installEl.getBoundingClientRect().top < window.innerHeight) {
        hash = "#" + selected.dataset.hash;
      }
      if (hash) link.setAttribute("href", link.getAttribute("href").split("#")[0] + hash);
    });
  });

  // One-click Copy buttons on every .cmd block (strips prompt .p and comment .c spans)
  var labels = document.documentElement.lang === "vi" ? ["Chép", "Đã chép"] : ["Copy", "Copied"];
  Array.prototype.forEach.call(document.querySelectorAll(".cmd"), function (box) {
    var pre = box.querySelector("pre");
    if (!pre || !navigator.clipboard) return;
    var button = document.createElement("button");
    button.type = "button";
    button.className = "copy";
    button.textContent = labels[0];
    button.setAttribute("aria-label", labels[0]);
    button.addEventListener("click", function () {
      var clone = pre.cloneNode(true);
      Array.prototype.forEach.call(clone.querySelectorAll(".p, .c"), function (node) { node.remove(); });
      var text = clone.textContent
        .split("\n")
        .map(function (line) { return line.replace(/\s+$/, ""); })
        .filter(function (line) { return line.length; })
        .join("\n");
      navigator.clipboard.writeText(text).then(function () {
        button.textContent = labels[1];
        button.setAttribute("data-done", "");
        setTimeout(function () {
          button.textContent = labels[0];
          button.removeAttribute("data-done");
        }, 1800);
      });
    });
    box.appendChild(button);
  });
})();
