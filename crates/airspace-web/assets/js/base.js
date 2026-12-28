(() => {
  "use strict";

  try {
    localStorage.removeItem("airspace.token");
  } catch {}

  const root = document.documentElement;
  const live = document.querySelector("[data-live]");
  const offline = document.querySelector("[data-offline]");
  const echoes = document.querySelector("[data-echo]");
  const toasts = document.querySelector("[data-toasts]");
  const pending = new Map();
  const regionHtml = new Map();
  let sample = Date.parse(offline?.dataset.sampledAt);
  let lost = offline ? !offline.hidden : false;
  let receivedReading = false;
  let feed;
  let hovered;
  let renewal;

  function elapsed(seconds) {
    const pad = value => String(value).padStart(2, "0");
    if (seconds < 60) return seconds + "s";
    if (seconds < 3600) return Math.floor(seconds / 60) + "m " + pad(seconds % 60) + "s";
    return Math.floor(seconds / 3600) + "h " + pad(Math.floor(seconds / 60) % 60) + "m";
  }

  function readingClock(ms) {
    const zone = offline.dataset.zone;
    if (zone) {
      try {
        return new Intl.DateTimeFormat("en-GB", {
          timeZone: zone, hourCycle: "h23", hour: "2-digit", minute: "2-digit", second: "2-digit"
        }).format(ms);
      } catch {
        // Use the daemon's offset when its zone is absent from the browser's time zone database.
      }
    }
    return new Date(ms + Number(offline.dataset.offset) * 1000).toISOString().slice(11, 19);
  }

  function tick() {
    const now = Date.now();
    if (lost) {
      if (Number.isFinite(sample)) {
        const label = offline.querySelector("[data-offline-label]");
        const text = "Offline · " + Math.max(0, Math.floor((now - sample) / 1000)) + " s";
        if (label.textContent !== text) label.textContent = text;
      }
      return;
    }
    for (const time of document.querySelectorAll("time[datetime][data-tick]")) {
      const start = Date.parse(time.dateTime);
      if (Number.isFinite(start)) {
        time.textContent = (time.dataset.tickPrefix || "") + elapsed(Math.max(0, Math.floor((now - start) / 1000)));
      }
    }
  }

  function contact(online, since) {
    if (Number.isFinite(since)) sample = since;
    lost = !online;
    root.classList.toggle("offline", lost);
    offline.hidden = online;
    if (lost && Number.isFinite(sample)) {
      offline.querySelector("[data-offline-last]").textContent = "last reading " + readingClock(sample) + " · retrying";
    }
    tick();
  }

  function openFeed() {
    const params = new URLSearchParams(location.search);
    params.set("view", decodeURIComponent(location.pathname));
    const source = new EventSource("/events?" + params);
    feed = source;
    receivedReading = false;
    source.addEventListener("regions", event => {
      const reading = JSON.parse(event.data);
      if (live.hasAttribute("data-reload-on-contact")) {
        location.reload();
        return;
      }
      receivedReading = true;
      contact(true, Date.parse(reading.sampled_at));
      for (const {id, html} of reading.regions) {
        if (regionHtml.get(id) === html) continue;
        const region = [...document.querySelectorAll("[data-region]")].find(element => element.dataset.region === id);
        if (region) {
          if (region.outerHTML !== html) updateRegion(region, html, regionHtml.get(id));
          regionHtml.set(id, html);
        }
      }
      settleWrites();
      echo();
      tick();
    });
    source.addEventListener("contact", event => {
      const {state, since} = JSON.parse(event.data);
      contact(state === "ok", state === "ok" || receivedReading || !Number.isFinite(sample) ? Date.parse(since) : NaN);
    });
    source.addEventListener("error", () => {
      if (feed !== source) return;
      contact(false);
      if (source.readyState === EventSource.CLOSED) {
        setTimeout(() => {
          if (feed === source) openFeed();
        }, 2000);
      }
    });
    source.addEventListener("signed-out", () => location.reload());
    source.addEventListener("toast", event => toast(JSON.parse(event.data).html, true));
  }

  function updateRegion(region, html, previous) {
    const template = document.createElement("template");
    template.innerHTML = html;
    const next = template.content.firstElementChild;
    if (!next) {
      region.outerHTML = html;
      return;
    }
    const readings = next.querySelectorAll("[data-limit-reading]");
    if (previous && readings.length) {
      const before = document.createElement("template");
      before.innerHTML = previous;
      const after = next.cloneNode(true);
      for (const part of [...before.content.querySelectorAll("[data-limit-reading]"),
        ...after.querySelectorAll("[data-limit-reading]")]) part.replaceChildren();
      if (before.content.firstElementChild.outerHTML === after.outerHTML) {
        region.querySelectorAll("[data-limit-reading]").forEach((part, index) => {
          if (part.innerHTML !== readings[index].innerHTML) part.replaceChildren(...readings[index].childNodes);
        });
        return;
      }
    }
    const saved = new Map([...region.querySelectorAll("[data-write-feedback]")]
      .map(group => [group.dataset.writeFeedback, group]));
    for (const group of next.querySelectorAll("[data-write-feedback]")) {
      const old = saved.get(group.dataset.writeFeedback);
      if (!old) continue;
      group.querySelector("[data-write-message]").textContent = old.querySelector("[data-write-message]").textContent;
      const previousFields = old.querySelectorAll("input[type=text]");
      group.querySelectorAll("input[type=text]").forEach((input, index) => {
        const previousInput = previousFields[index];
        if (previousInput && previousInput.value !== previousInput.defaultValue) input.value = previousInput.value;
      });
    }
    for (const group of next.querySelectorAll("[data-duration-group][id]")) {
      const old = document.getElementById(group.id);
      if (old && region.contains(old)) group.replaceWith(old);
    }
    if (region.querySelector('[data-menu-toggle][aria-expanded="true"]')) {
      const menu = next.querySelector("[data-menu-root]");
      if (menu) setMenu(menu, true);
    }
    region.replaceWith(next);
  }

  function toast(content, markup = false) {
    if (!toasts) return;
    const item = document.createElement("div");
    item.className = markup ? "toast-item" : "toast-item message";
    if (markup) {
      item.innerHTML = content;
    } else {
      item.textContent = content;
    }
    toasts.append(item);
    setTimeout(() => item.remove(), 5000);
  }

  function setMenu(menuRoot, open, restoreFocus = false) {
    const toggle = menuRoot.querySelector("[data-menu-toggle]");
    menuRoot.querySelector("[data-menu]").hidden = !open;
    toggle.setAttribute("aria-expanded", String(open));
    if (restoreFocus) toggle.focus();
  }

  function chooseDuration(button) {
    const group = button.closest("[data-duration-group]");
    const duration = button.dataset.duration;
    for (const option of group.querySelectorAll("[data-duration]")) {
      option.setAttribute("aria-pressed", String(option === button));
    }
    group.querySelector("[name=for_ms]").value = duration === "until" ? "" : duration;
    const until = group.querySelector("[name=until]");
    until.hidden = until.disabled = duration !== "until";
    until.required = duration === "until";
    if (!until.hidden) until.focus();
    echo();
  }

  function durationSource(control) {
    const id = control.dataset.durationSource;
    return id ? document.getElementById(id) : null;
  }

  function fields(control, source) {
    const entries = control instanceof HTMLFormElement ? [...new FormData(control)] : [];
    if (source) {
      for (const input of source.querySelectorAll("input[name]:enabled")) entries.push([input.name, input.value]);
    }
    return entries;
  }

  function argsFor(control, stepper) {
    const args = JSON.parse(control.dataset.args || "{}");
    if (!args || typeof args !== "object" || Array.isArray(args)) throw new Error("Invalid arguments");
    if (control.hasAttribute("data-profile-limits")) {
      const cpu = control.elements.cpu.value.trim();
      args.limits = {
        cpu: cpu && Number.isFinite(Number(cpu)) ? Number(cpu) : cpu,
        memory: control.elements.memory.value.trim()
      };
    }
    const source = durationSource(control);
    for (const [name, value] of fields(control, source)) {
      if (args.limits && (name === "cpu" || name === "memory")) continue;
      if (value === "" && (name === "for_ms" || name === "until")) continue;
      if (["threads", "for_ms", "runs", "seed"].includes(name) && value !== "") {
        args[name] = Number(value);
      } else {
        args[name] = value;
      }
    }
    if (stepper) {
      const key = stepper.dataset.key || "threads";
      const next = Number(args[key]) + Number(stepper.dataset.step);
      const minimum = Number(stepper.dataset.min ?? 1);
      const maximum = Number(stepper.dataset.max ?? Number.MAX_SAFE_INTEGER);
      if (!Number.isSafeInteger(next) || next < minimum || next > maximum) return null;
      args[key] = next;
    }
    return args;
  }

  function command(control) {
    if (!control) return "";
    const base = control.dataset.cmd;
    if (control.dataset.op !== "profile_use" && control.dataset.op !== "hold_threads") return base;
    const args = pending.get(keyFor(control))?.args || argsFor(control);
    const duration = args.until ? " --until " + args.until
      : args.for_ms ? " --for " + (args.for_ms / 3600000) + "h" : "";
    if (control.hasAttribute("data-profile-limits")) {
      const {cpu, memory} = args.limits;
      return base + " --cpu " + shellWord(String(cpu)) + " --memory " + shellWord(memory) + duration;
    }
    if (control.dataset.durationSource) return base + duration;
    if (control.matches("form.hold-form")) {
      const purpose = args.purpose || "";
      return "aspc hold threads " + (args.threads || 1) + " --purpose " + shellWord(purpose) + duration;
    }
    return base;
  }

  function shellWord(value) {
    return /^[\w.%-]+$/.test(value) ? value : "'" + value.replace(/'/g, "'\"'\"'") + "'";
  }

  function echo() {
    for (const form of document.querySelectorAll("form[data-profile-limits]")) {
      form.querySelector("[data-inline-command]").textContent = command(form);
    }
    if (!echoes) return;
    const hoveredControl = hovered?.isConnected ? hovered : null;
    const control = hoveredControl || document.activeElement?.closest("[data-cmd]");
    let text = control?.dataset.cmd || "";
    try {
      text = command(control);
    } catch {
      // A malformed operation can still show its declared command.
    }
    echoes.textContent = text || echoes.dataset.default || "";
    echoes.hidden = !echoes.textContent;
  }

  function keyFor(control) {
    // The limits form declares the same operation as the profile's Use form, but sends other arguments.
    return JSON.stringify([control.dataset.op, control.dataset.args, control.dataset.cmd,
      control.hasAttribute("data-profile-limits")]);
  }

  function sizeBytes(size) {
    const match = /^(\d+(?:\.\d+)?)\s*(?:([KMGT])(?:iB|i)?)?$/.exec(size);
    return match ? Math.floor(Number(match[1]) * 1024 ** " KMGT".indexOf(match[2] || " ")) : NaN;
  }

  // A percentage or "auto" resolves on the host, so no reading can confirm it here.
  function inForce({cpu, memory}) {
    const reading = document.querySelector("[data-cpu-in-force]");
    return Boolean(reading) && Math.abs(Number(reading.dataset.cpuInForce) - cpu) < 0.001
      && Number(reading.dataset.memoryInForce) === sizeBytes(memory);
  }

  function disable(control, write) {
    const inputs = control.matches("form") ? Array.from(control.elements) : [control, ...control.querySelectorAll("button[data-step]")];
    for (const input of inputs) {
      if ("disabled" in input && !input.disabled) {
        input.disabled = true;
        write.disabled.push(input);
      }
    }
  }

  function unlock(key, write) {
    for (const input of write.disabled) input.disabled = false;
    pending.delete(key);
  }

  function settleWrites() {
    for (const [key, write] of pending) {
      if (!write.waiting) continue;
      unlock(key, write);
      if (write.unknown) {
        write.feedback?.(write.args.limits && !inForce(write.args.limits)
          ? "The outcome was unknown. The requested limits are not confirmed; the profile list shows the limits in force."
          : "The outcome was unknown. The displayed values are current.");
      }
    }
    for (const control of document.querySelectorAll("[data-op]")) {
      const write = pending.get(keyFor(control));
      if (write) disable(control, write);
    }
  }

  function awaitReading() {
    if (renewal !== undefined) return;
    // An unchanged snapshot may never send a regions event. A new stream starts with a full reading.
    renewal = setTimeout(() => {
      renewal = undefined;
      if (feed && [...pending.values()].some(write => write.waiting)) {
        feed.close();
        openFeed();
      }
    }, 2500);
  }

  function writeFeedback(control) {
    const group = control.closest("[data-write-feedback]");
    if (!group) return null;
    const key = group.dataset.writeFeedback;
    return message => {
      const current = [...document.querySelectorAll("[data-write-feedback]")]
        .find(candidate => candidate.dataset.writeFeedback === key);
      if (current) current.querySelector("[data-write-message]").textContent = message;
    };
  }

  // A reading carries over changed inputs, so only a refused entry may stay changed.
  function discardEntry(control) {
    const key = control.closest("[data-write-feedback]")?.dataset.writeFeedback;
    for (const group of document.querySelectorAll("[data-write-feedback]")) {
      if (group.dataset.writeFeedback !== key) continue;
      for (const input of group.querySelectorAll("input[type=text]")) input.value = input.defaultValue;
    }
  }

  async function post(control, stepper) {
    const op = control.dataset.op;
    const key = keyFor(control);
    if (pending.has(key) || control.disabled) return;
    const feedback = writeFeedback(control);
    const report = feedback || toast;
    const reportUnknown = () => {
      write.unknown = true;
      report(feedback ? "The outcome is unknown. Reading profiles again…" : "No answer");
    };
    let args;
    try {
      args = argsFor(control, stepper);
    } catch {
      report("Invalid control");
      return;
    }
    if (!args) return;
    const source = durationSource(control);
    if (source && !source.querySelector("[name=until]").reportValidity()) return;
    if (feedback) feedback("");
    let refused = false;
    const write = {args, disabled: [], waiting: false, feedback};
    pending.set(key, write);
    disable(control, write);
    try {
      const response = await fetch("/api/" + encodeURIComponent(op), {
        method: "POST",
        headers: {"Content-Type": "application/json"},
        body: JSON.stringify(args)
      });
      if (response.status === 401) {
        location.reload();
      } else if (response.status === 409 && !feedback) {
        toast((args.id ? args.id + " " : "") + "cancel too late");
      } else if (response.status === 504) {
        reportUnknown();
      } else if (!response.ok) {
        const error = await response.json().catch(() => ({}));
        if (error.code === "outcome_unknown") {
          reportUnknown();
        } else {
          report(error.message || "Change refused");
          refused = Boolean(feedback);
        }
      }
    } catch {
      reportUnknown();
    } finally {
      write.waiting = true;
      if (refused) unlock(key, write);
      else {
        discardEntry(control);
        awaitReading();
      }
    }
  }

  async function copy(value) {
    if (navigator.clipboard) {
      try {
        await navigator.clipboard.writeText(value);
        return;
      } catch {
        // The selection fallback also works when the Clipboard API denies permission.
      }
    }
    const previous = document.activeElement;
    const input = document.createElement("textarea");
    input.className = "clipboard-source";
    input.value = value;
    input.readOnly = true;
    document.body.append(input);
    input.select();
    document.execCommand("copy");
    input.remove();
    previous?.focus({preventScroll: true});
  }

  document.addEventListener("submit", event => {
    const form = event.target.closest("form[data-op]");
    if (form) {
      event.preventDefault();
      post(form);
    }
  });

  document.addEventListener("click", event => {
    const target = event.target;
    const menuRoot = target.closest("[data-menu-root]");
    for (const menu of document.querySelectorAll("[data-menu-root]")) {
      if (menu !== menuRoot) setMenu(menu, false);
    }
    const toggle = target.closest("[data-menu-toggle]");
    if (toggle) setMenu(menuRoot, toggle.getAttribute("aria-expanded") !== "true");
    const duration = target.closest("[data-duration]");
    if (duration) chooseDuration(duration);

    const copyTarget = target.closest("[data-copy]");
    if (copyTarget) {
      event.preventDefault();
      copy(copyTarget.dataset.copy);
      return;
    }
    const stepper = target.closest("[data-step]");
    const control = target.closest("[data-op]");
    if (control && (!control.matches("form") || stepper)) {
      event.preventDefault();
      post(control, stepper);
    }
  });

  document.addEventListener("keydown", event => {
    if (event.key === "Escape") {
      const toggle = document.querySelector('[data-menu-toggle][aria-expanded="true"]');
      if (toggle) {
        event.preventDefault();
        setMenu(toggle.closest("[data-menu-root]"), false, true);
      }
    }
    if (event.key.toLowerCase() === "c" && !event.ctrlKey && !event.metaKey && !event.altKey
        && !event.target.closest("input, textarea, select, [contenteditable]")) {
      const target = event.target.closest("[data-copy]");
      const value = target ? target.dataset.copy : echoes?.textContent;
      if (value) {
        event.preventDefault();
        copy(value);
      }
    }
  });

  document.addEventListener("mouseover", event => {
    hovered = event.target.closest("[data-cmd]");
    echo();
  });
  document.addEventListener("mouseout", event => {
    hovered = event.relatedTarget instanceof Element ? event.relatedTarget.closest("[data-cmd]") : null;
    echo();
  });
  document.addEventListener("focusin", () => {
    hovered = null;
    echo();
  });
  document.addEventListener("focusout", () => queueMicrotask(echo));
  document.addEventListener("input", echo);

  if (live) {
    echo();
    openFeed();
    setInterval(tick, 1000);
  }
})();
