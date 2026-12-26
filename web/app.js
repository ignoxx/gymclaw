/* View of gymclaw state. Presentation only, except the Memory tab (the agent's notes and extensions) and the
   Exercises tab (plan targets), which edit through gymclaw's own tools. Made first for Telegram: the bot's
   menu button opens it as a Mini App (see "Telegram" below); a browser gets the same page. */
const SVG = 'http://www.w3.org/2000/svg';
const WEEKDAYS = ['Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat', 'Sun'];
let restTimer = null;
let state = null;
let selectedExercise = null;
const now = () => Date.now();
// CSS class from a data value, always prefixed: ('crowd', 'A few') → 'crowd-a-few'. A bare value can
// collide with a layout class (crowd "Empty" picked up the `.empty` placeholder margin).
const dataClass = (kind, value) => `${kind}-${String(value || '').toLowerCase().replace(/[^a-z0-9]+/g, '-')}`;

/* ---------- Telegram ----------
   `tg` is the Mini App API when Telegram opened the page, else null (a browser, or telegram.org didn't
   load), and every Telegram call is skipped. Features are gated on the client's Bot API version.
   telegram-web-app.js loads `async` so it never blocks first paint or data fetches; `initTelegram()`
   binds as soon as it is ready (immediately if cached, else on its load event). */
function readInitData() {
  const fromSdk = window.Telegram?.WebApp?.initData || '';
  if (fromSdk) {
    try { sessionStorage.setItem('gymclaw_init_data', fromSdk); } catch { /* private mode */ }
    return fromSdk;
  }
  try {
    const fromHash = new URLSearchParams(location.hash.replace(/^#/, '')).get('tgWebAppData') || '';
    if (fromHash) {
      sessionStorage.setItem('gymclaw_init_data', fromHash);
      return fromHash;
    }
    return sessionStorage.getItem('gymclaw_init_data') || '';
  } catch {
    return '';
  }
}
let tgInitData = readInitData();
let tg = null;
let tgBound = false;
const tgHas = version => Boolean(tg?.isVersionAtLeast(version));
const apiHeaders = (extra = {}) => {
  const data = readInitData();
  if (data) tgInitData = data;
  return data ? { ...extra, 'X-Telegram-Init-Data': data } : extra;
};
const haptic = {
  // A light tick when a choice changes: tabs, toggles, scrubbing a chart.
  select: () => tgHas('6.1') && tg.HapticFeedback.selectionChanged(),
  // A save worked or failed; a rest is over.
  done: (ok = true) => tgHas('6.1') && tg.HapticFeedback.notificationOccurred(ok ? 'success' : 'error'),
};
const token = name => getComputedStyle(document.documentElement).getPropertyValue(name).trim();
// Fallback hexes matching styles.css: on Mini App reopen telegram-web-app.js is cached while
// styles.css is no-store, so app.js can run before styles apply and token() returns "".
// Telegram's colour setters throw on empty/invalid hex, which would abort the rest of app.js.
const TG_COLORS = {
  light: { paper: '#f1f1eb', white: '#fcfcf8', lime: '#d7f580', onLime: '#242824' },
  dark: { paper: '#121412', white: '#1b1e1b', lime: '#d7f580', onLime: '#242824' },
};
const tgColor = (cssVar, key) => token(cssVar) || TG_COLORS[document.documentElement.dataset.theme === 'dark' ? 'dark' : 'light'][key];
// Isolate Telegram SDK calls so a client quirk or unsupported call never aborts app startup.
const tgTry = fn => { try { fn(); } catch (e) { console.warn('[tg]', e); } };

/* Our palette, light or dark as Telegram is, with Telegram's header, background and bottom bar painted
   to match so the page reads as part of the app. */
function applyTelegramTheme() {
  document.documentElement.dataset.theme = tg.colorScheme === 'dark' ? 'dark' : 'light';
  if (tgHas('6.9')) tgTry(() => tg.setHeaderColor(tgColor('--paper', 'paper')));
  if (tgHas('6.1')) tgTry(() => tg.setBackgroundColor(tgColor('--paper', 'paper')));
  if (tgHas('7.10')) tgTry(() => tg.setBottomBarColor(tgColor('--white', 'white')));
}

/* Telegram's back button: closes the exercise sheet, else goes back to Today. */
function syncBack() {
  if (!tgHas('6.1')) return;
  tgTry(() => {
    if (document.getElementById('ex-detail').open || activeTab() !== 'today') tg.BackButton.show();
    else tg.BackButton.hide();
  });
}

/* Telegram's main button does the screen's one main thing: save an edited plan form while the exercise
   sheet is open, else log the live set on Today. In a browser each has its own button on the page
   (styles.css hides those in Telegram). An unsaved edit asks before the app closes. */
let dirtyForm = null;
let liveAction = null;
let mainRun = null;
function syncMain() {
  const sheet = document.getElementById('ex-detail').open;
  const action = sheet ? dirtyForm && { text: dirtyForm.dataset.label, run: () => dirtyForm.requestSubmit() }
    : activeTab() === 'today' ? liveAction : null;
  mainRun = action?.run || null;
  if (!tg) return;
  if (action) tgTry(() => tg.MainButton.setParams({
    text: action.text,
    color: tgColor('--lime', 'lime'),
    text_color: tgColor('--on-lime', 'onLime'),
    is_visible: true,
    is_active: !action.busy,
  }));
  else tgTry(() => tg.MainButton.hide());
  if (tgHas('6.2')) tgTry(() => (dirtyForm ? tg.enableClosingConfirmation() : tg.disableClosingConfirmation()));
}
function markDirty(form, label) { form.dataset.label = label; dirtyForm = form; syncMain(); }
function clearDirty() { dirtyForm = null; tg?.MainButton.hideProgress(); syncMain(); }

let active = true;
function initTelegram() {
  if (tgBound) return;
  const webApp = window.Telegram?.WebApp || null;
  const data = readInitData();
  if (data) tgInitData = data;
  if (!tgInitData || !webApp) return;
  tgBound = true;
  tg = webApp;
  document.documentElement.classList.add('tg');
  applyTelegramTheme();
  tgTry(() => tg.onEvent('themeChanged', applyTelegramTheme));
  // On phones the page fills the screen: no header strip, Telegram's Close and ⋯ float over our own
  // background (styles.css keeps content clear of them). Desktop and older clients expand instead.
  if (tgHas('8.0') && ['ios', 'android'].includes(tg.platform)) {
    const syncFull = () => document.documentElement.classList.toggle('tg-full', Boolean(tg.isFullscreen));
    syncFull();
    tgTry(() => tg.onEvent('fullscreenChanged', syncFull));
    tgTry(() => tg.onEvent('fullscreenFailed', event => {
      syncFull();
      if (event?.error !== 'ALREADY_FULLSCREEN') tgTry(() => tg.expand());
    }));
    tgTry(() => tg.requestFullscreen());
  } else {
    tgTry(() => tg.expand());
  }
  // Scrubbing a chart would otherwise drag the whole app down; Close stays in Telegram's header.
  if (tgHas('7.7')) tgTry(() => tg.disableVerticalSwipes());
  if (tgHas('6.1')) tgTry(() => tg.BackButton.onClick(() => {
    const dialog = document.getElementById('ex-detail');
    if (dialog.open) closeSheet();
    else goTab('today');
  }));
  tgTry(() => tg.MainButton.onClick(() => mainRun?.()));
  if (tgHas('8.0')) {
    tgTry(() => tg.onEvent('activated', () => { active = true; refresh(); }));
    tgTry(() => tg.onEvent('deactivated', () => { active = false; }));
  }
  syncBack();
  syncMain();
  tgTry(() => tg.ready());
}
if (tgInitData) document.documentElement.classList.add('tg');

function el(tag, className, text) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined && text !== null) node.textContent = text;
  return node;
}

function btn(className, text, onClick, attrs) {
  const b = el('button', className, text);
  b.type = 'button';
  if (attrs) Object.entries(attrs).forEach(([k, v]) => b.setAttribute(k, String(v)));
  if (onClick) b.addEventListener('click', onClick);
  return b;
}

function holdToRepeat(button, bump, delay = 450, interval = 110) {
  let hold, held = false, startY = 0;
  const stop = () => { clearTimeout(hold); clearInterval(hold); };
  button.addEventListener('pointerdown', event => {
    if (event.button) return;
    held = false;
    startY = event.clientY;
    hold = setTimeout(() => { held = true; bump(); hold = setInterval(bump, interval); }, delay);
  });
  button.addEventListener('pointermove', event => { if (Math.abs(event.clientY - startY) > 10) stop(); });
  ['pointerup', 'pointerleave', 'pointercancel'].forEach(type => button.addEventListener(type, stop));
  button.addEventListener('click', () => { if (!held) bump(); held = false; });
  return stop;
}

function openSheet(extraClass = '') {
  const dialog = document.getElementById('ex-detail');
  const sheet = el('div', extraClass ? `ex-sheet ${extraClass}` : 'ex-sheet');
  dialog.replaceChildren(sheet);
  sheet.append(btn('ex-close', '×', closeSheet, { 'aria-label': 'Close' }));
  return { dialog, sheet };
}

function showSheet(dialog, clear = true) {
  if (!dialog.open) dialog.showModal();
  syncBack();
  if (clear) clearDirty();
}

async function runTool(name, payload, okMsg, onDone) {
  try {
    await toolCall(name, payload);
    haptic.done();
    if (onDone) onDone();
    if (okMsg) toast(okMsg);
    return true;
  } catch (e) {
    haptic.done(false);
    toast(e.message, true);
    return false;
  }
}

function svgEl(tag, attributes) {
  const node = document.createElementNS(SVG, tag);
  Object.entries(attributes).forEach(([key, value]) => node.setAttribute(key, String(value)));
  return node;
}

function svgText(x, y, text, attributes = {}) {
  const node = svgEl('text', { x, y, class: 'label', ...attributes });
  node.textContent = text;
  return node;
}

function ago(iso) {
  const minutes = Math.max(0, Math.round((now() - Date.parse(iso)) / 60000));
  if (minutes < 1) return 'just now';
  if (minutes < 60) return `${minutes} min ago`;
  return minutes < 1440 ? `${Math.floor(minutes / 60)} h ago` : `${Math.floor(minutes / 1440)} d ago`;
}

const clock = minutes => `${String(Math.floor(minutes / 60) % 24).padStart(2, '0')}:${String(Math.round(minutes % 60)).padStart(2, '0')}`;
const KG_PER_LB = 0.45359237;
const isLb = () => state?.unit === 'lb';
const weightUnit = () => isLb() ? 'lb' : 'kg';
const toDisplay = kg => kg === null || kg === undefined ? kg : isLb() ? Math.round((kg / KG_PER_LB) * 2) / 2 : kg;
const toDisplayBody = kg => kg === null || kg === undefined ? kg : isLb() ? Math.round((kg / KG_PER_LB) * 10) / 10 : kg;
const bodyWeightText = kg => `${Number(toDisplayBody(kg))} ${weightUnit()}`;
const toKg = v => v === null || v === undefined ? v : isLb() ? Math.round(v * KG_PER_LB * 100) / 100 : v;
const tonnes = kg => {
  if (isLb()) { const lb = kg / KG_PER_LB; return lb >= 1000 ? `${(lb / 1000).toFixed(1)}k lb` : `${Math.round(lb)} lb`; }
  return kg >= 1000 ? `${(kg / 1000).toFixed(1)} t` : `${Math.round(kg)} kg`;
};
const kgs = value => `${Number(toDisplay(value))} ${weightUnit()}`;

function crowdLabel(session) {
  if (session.crowd) return session.crowd;
  return session.count !== null && session.count !== undefined ? `~${session.count} ppl` : null;
}

/* An exercise picture. No picture (or one that fails to load) leaves an empty, quiet space, never a
   broken-image box. Lazy-loaded via IntersectionObserver with a tiny blurred silhouette placeholder
   (LQIP) painted immediately so slow Wi-Fi never shows blank boxes or layout pop-in. */
const previews = Object.create(null);
const loadedImgs = new Set();
function mergePreviews(map) {
  if (!map) return;
  for (const [url, uri] of Object.entries(map)) {
    if (url && uri) previews[url] = uri;
  }
}
function loadFullThumb(image) {
  const url = image.dataset.src;
  if (!url) return;
  delete image.dataset.src;
  const full = new Image();
  full.decoding = 'async';
  full.onload = () => {
    loadedImgs.add(url);
    image.src = url;
    image.classList.remove('img-lqip');
  };
  full.onerror = () => {
    image.classList.remove('img-lqip');
    image.dataset.missing = '';
  };
  full.src = url;
}
const imgObserver = typeof IntersectionObserver !== 'undefined'
  ? new IntersectionObserver(entries => {
    for (const entry of entries) {
      if (!entry.isIntersecting) continue;
      imgObserver.unobserve(entry.target);
      loadFullThumb(entry.target);
    }
  }, { rootMargin: '200px 0px' })
  : null;
function pruneImgObserver() {
  if (!imgObserver) return;
  imgObserver.disconnect();
  document.querySelectorAll('img[data-src]').forEach(img => imgObserver.observe(img));
}

function thumb(url) {
  const image = el('img');
  image.alt = '';
  image.decoding = 'async';
  if (!url) {
    image.dataset.missing = '';
    return image;
  }
  if (loadedImgs.has(url)) {
    image.addEventListener('error', () => { image.dataset.missing = ''; });
    image.src = url;
    return image;
  }
  const preview = previews[url];
  if (preview) {
    image.src = preview;
    image.classList.add('img-lqip');
    image.dataset.src = url;
    if (imgObserver) imgObserver.observe(image);
    else loadFullThumb(image);
    return image;
  }
  image.loading = 'lazy';
  image.addEventListener('load', () => loadedImgs.add(url));
  image.addEventListener('error', () => { image.dataset.missing = ''; });
  image.src = url;
  return image;
}

/* One tooltip for every chart. Values lead, labels follow. */
const tooltip = document.getElementById('tooltip');
function showTip(event, title, rows) {
  tooltip.replaceChildren(el('div', 'tip-title', title));
  for (const [value, label, kind] of rows) {
    const row = el('div', 'tip-row');
    if (kind) row.append(el('i', `tip-key ${kind}`));
    row.append(el('strong', '', value), el('span', '', label));
    tooltip.append(row);
  }
  tooltip.hidden = false;
  const box = tooltip.getBoundingClientRect();
  const left = Math.min(window.innerWidth - box.width - 8, event.clientX + 14);
  tooltip.style.left = `${Math.max(8, left) + window.scrollX}px`;
  tooltip.style.top = `${Math.max(8, event.clientY - box.height - 12) + window.scrollY}px`;
}
// The crosshair a tooltip belongs to, hidden with it.
let clearHover = null;
const hideTip = () => { tooltip.hidden = true; clearHover?.(); clearHover = null; };
/* Hover with a mouse; tap or drag with a finger. A touch tooltip stays after the finger lifts, until
   the next tap elsewhere, so it can be read. */
function hover(node, show, hide = hideTip) {
  // A finger starting a page scroll on a chart is a pointerdown too: touch shows on a tap (pointerup) or
  // a sideways drag (pointermove; a vertical one scrolls the page and cancels the pointer instead).
  node.addEventListener('pointermove', show);
  node.addEventListener('pointerdown', event => { if (event.pointerType !== 'touch') show(event); });
  node.addEventListener('pointerup', event => { if (event.pointerType === 'touch') show(event); });
  node.addEventListener('pointerleave', event => { if (event.pointerType !== 'touch') hide(); });
}
document.addEventListener('pointerdown', event => { if (!event.target.closest?.('.hit, .bar-row, .hm-cell')) hideTip(); });

/* Chart frame: an SVG sized to its container, with y gridlines. */
function frame(box, top, { height = 160, left = 30, label = 'Chart' } = {}) {
  box.replaceChildren();
  const W = Math.max(280, box.clientWidth || 520), H = height, L = left, R = 10, T = 10, B = 26;
  const svg = svgEl('svg', { viewBox: `0 0 ${W} ${H}`, role: 'img', 'aria-label': label });
  const y = value => T + (1 - value / top) * (H - T - B);
  for (const value of [0, top / 2, top]) {
    svg.append(svgEl('line', { x1: L, x2: W - R, y1: y(value), y2: y(value), class: 'grid' }));
    svg.append(svgText(L - 8, y(value) + 3, Number.isInteger(value) ? value : value.toFixed(1), { 'text-anchor': 'end' }));
  }
  box.append(svg);
  return { svg, W, H, L, R, T, B, y };
}

const niceTop = peak => peak <= 5 ? 5 : peak <= 10 ? 10 : Math.ceil(peak / 10) * 10;

/* Crosshair: the nearest data position to the pointer gets a hairline and a tooltip. */
function crosshair(chart, xs, describe) {
  const line = svgEl('line', { y1: chart.T, y2: chart.H - chart.B, class: 'crosshair', visibility: 'hidden' });
  const dot = svgEl('circle', { r: 4.5, class: 'hover-dot', visibility: 'hidden' });
  const hit = svgEl('rect', { x: chart.L, y: 0, width: chart.W - chart.L - chart.R, height: chart.H, class: 'hit' });
  chart.svg.append(line, dot, hit);
  let shown = -1;
  const clear = () => { line.setAttribute('visibility', 'hidden'); dot.setAttribute('visibility', 'hidden'); shown = -1; };
  hover(hit, event => {
    const rect = chart.svg.getBoundingClientRect();
    const px = (event.clientX - rect.left) * chart.W / rect.width;
    let index = 0;
    xs.forEach((x, i) => { if (Math.abs(x - px) < Math.abs(xs[index] - px)) index = i; });
    // A finger scrubbing across points ticks once per point.
    if (event.pointerType === 'touch' && index !== shown) haptic.select();
    shown = index;
    const info = describe(index);
    line.setAttribute('x1', xs[index]); line.setAttribute('x2', xs[index]); line.setAttribute('visibility', 'visible');
    if (info.y !== undefined) { dot.setAttribute('cx', xs[index]); dot.setAttribute('cy', info.y); dot.setAttribute('visibility', 'visible'); }
    showTip(event, info.title, info.rows);
    clearHover = clear;
  });
}

/* ---------- Today ---------- */

function renderWeek(days, range) {
  const week = document.getElementById('week');
  const prevScroll = week.scrollLeft;
  week.replaceChildren();
  for (const day of days) {
    const column = el('div', `day${day.today ? ' today' : ''}`);
    const heading = el('div', 'day-heading');
    heading.append(el('span', '', day.today ? 'Today' : day.name), el('strong', '', day.date));
    const session = day.session;
    const slot = el('div', 'slot');
    if (session) {
      slot.classList.add('training', dataClass('status', session.status));
      slot.append(el('b', '', session.start), el('span', '', session.template));
      const crowd = crowdLabel(session);
      if (crowd) slot.append(el('em', `crowd ${dataClass('crowd', session.crowd)}`, crowd));
    } else {
      slot.classList.add('rest');
      slot.setAttribute('aria-label', 'Rest day');
    }
    column.append(heading, slot);
    week.append(column);
  }
  week.scrollLeft = prevScroll;
  const count = days.filter(day => day.session).length;
  document.getElementById('range').textContent = range;
  document.getElementById('session-count').textContent = `${count} session${count === 1 ? '' : 's'}`;
}

/* ---------- Gym attendance ----------
   Times are local wall-clock minutes since 1970 (server-side, profile timezone), so a
   Date read with getUTC* gives local calendar fields without any timezone math. */
const DAY = 1440;
const crowdView = { view: 'today', back: 0 };
/* How far › pages ahead per view (negative `back`). The forecast is a typical-weekday curve, so
   a month out is as good as it gets; further only repeats the same weeks. */
const CROWD_AHEAD = { today: 7, '24h': 7, week: 4, month: 1 };
const local = minutes => new Date(minutes * 60000);
const dayStart = minutes => Math.floor(minutes / DAY) * DAY;
const weekStart = minutes => dayStart(minutes) - ((local(minutes).getUTCDay() + 6) % 7) * DAY;
const monthStart = (minutes, back) => { const d = local(minutes); return Date.UTC(d.getUTCFullYear(), d.getUTCMonth() - back, 1) / 60000; };
const dateLabel = (minutes, options) => local(minutes).toLocaleDateString('en-GB', { timeZone: 'UTC', ...options });
const dayLabel = minutes => dateLabel(minutes, { weekday: 'short', day: 'numeric', month: 'short' });

/* [start, end) of the selected window; `until` clips the axis (Today runs 0:00 → now). */
function crowdWindow(view, back, now) {
  if (view === '24h') return { start: now - (back + 1) * DAY, end: now - back * DAY };
  if (view === 'week') { const start = weekStart(now) - back * 7 * DAY; return { start, end: start + 7 * DAY }; }
  if (view === 'month') return { start: monthStart(now, back), end: monthStart(now, back - 1) };
  const start = dayStart(now) - back * DAY;
  return { start, end: back ? start + DAY : now };
}

function crowdTitle(view, back, { start, end }) {
  if (view === '24h') return back ? `24 h to ${dayLabel(end)} ${clock(end % DAY)}` : 'Last 24 h';
  if (view === 'week') return `${dateLabel(start, { day: 'numeric', month: 'short' })} – ${dateLabel(end - DAY, { day: 'numeric', month: 'short' })}`;
  if (view === 'month') return dateLabel(start, { month: 'long', year: 'numeric' });
  return back === 0 ? 'Today' : back === 1 ? 'Yesterday' : back === -1 ? 'Tomorrow' : dayLabel(start);
}

/* Typical day for `day`'s weekday: per hour, mean of each earlier same-weekday's mean (13 weeks). */
function typicalDay(series, day) {
  const hours = new Map();
  for (const [m, count] of series) {
    const back = day - dayStart(m);
    if (back <= 0 || back > 91 * DAY || back % (7 * DAY)) continue;
    const hour = Math.floor((m % DAY) / 60);
    const dates = hours.get(hour) || new Map();
    dates.set(back, [...(dates.get(back) || []), count]);
    hours.set(hour, dates);
  }
  const avg = values => values.reduce((a, b) => a + b, 0) / values.length;
  return [...hours.entries()].sort((a, b) => a[0] - b[0])
    .map(([hour, dates]) => [day + hour * 60 + 30, Math.round(avg([...dates.values()].map(avg)) * 10) / 10]);
}

/* Forecast for [start, end): each day's typical curve from today on. Later weeks reuse this
   week's curve for the weekday, so the forecast rests on the most recent history. */
function forecastSpan(series, start, end, now) {
  const today = dayStart(now), curves = new Map(), out = [];
  for (let day = dayStart(Math.max(start, now)); day < end; day += DAY) {
    const shift = Math.floor((day - today) / (7 * DAY)) * 7 * DAY;
    if (!curves.has(day - shift)) curves.set(day - shift, typicalDay(series, day - shift));
    out.push(...curves.get(day - shift).map(([m, v]) => [m + shift, v]));
  }
  return out.filter(([m]) => m >= start && m < end);
}

/* Month view averages readings per hour to keep the line readable. */
function hourlyMeans(points) {
  const hours = new Map();
  for (const [m, count] of points) { const h = Math.floor(m / 60) * 60; hours.set(h, [...(hours.get(h) || []), count]); }
  return [...hours.entries()].map(([h, values]) => [h + 30, Math.round(values.reduce((a, b) => a + b, 0) / values.length * 10) / 10]);
}

function axisTicks(view, start, end, width) {
  // Week labels sit mid-day; renderAttendance draws the midnight separators.
  if (view === 'week') return Array.from({ length: 7 }, (_, i) => [start + i * DAY + DAY / 2, dateLabel(start + i * DAY, { weekday: 'short', day: 'numeric' })]);
  if (view === 'month') {
    const ticks = [];
    for (let m = start; m < end; m += 7 * DAY) ticks.push([m, dateLabel(m, { day: 'numeric', month: 'short' })]);
    return ticks;
  }
  const hours = (end - start) / 60;
  const step = [1, 2, 3, 4, 6, 12].find(s => hours / s <= width / 55) || 12;
  const ticks = [];
  for (let m = Math.ceil(start / (step * 60)) * step * 60; m <= end; m += step * 60) ticks.push([m, clock(m % DAY)]);
  return ticks;
}

function renderAttendance(crowd) {
  const box = document.getElementById('chart');
  const series = crowd.series || [];
  const now = crowd.local_now;
  const { view, back } = crowdView;
  const window_ = crowdWindow(view, back, now);
  const { start, end } = window_;
  document.querySelectorAll('.crowd-nav .segmented button').forEach(button => button.setAttribute('aria-pressed', String(button.dataset.view === view)));
  document.getElementById('crowd-title').textContent = crowdTitle(view, back, window_);
  document.getElementById('crowd-prev').disabled = !series.length || series[0][0] >= start;
  document.getElementById('crowd-next').disabled = back <= -CROWD_AHEAD[view];
  const raw = series.filter(([m]) => m >= start && m < end);
  const points = view === 'month' ? hourlyMeans(raw) : raw;
  // Anything past now is forecast: the typical curve (day views) or each day's typical curve.
  const windowEnd = view === 'today' ? start + DAY : end;
  const ahead = windowEnd > now;
  const typical = view === 'today'
    ? (back === 0 && crowd.typical && !state?.plans ? crowd.typical : typicalDay(series, start)).filter(([m]) => m < windowEnd)
    : [];
  const later = !ahead ? [] : (view === 'today' ? typical : forecastSpan(series, start, end, now)).filter(([m]) => m > now);
  document.getElementById('legend-day').textContent = view === 'today' ? crowdTitle(view, back, window_) : 'Check-ins';
  const typicalKey = document.getElementById('legend-typical');
  typicalKey.hidden = typical.length < 2;
  typicalKey.textContent = `Typical ${dateLabel(start, { weekday: 'long' })}`;
  const stats = document.getElementById('crowd-stats');
  if (raw.length) {
    const peak = raw.reduce((best, point) => point[1] > best[1] ? point : best);
    const when = view === 'today' ? clock(peak[0] % DAY) : `${dayLabel(peak[0])} ${clock(peak[0] % DAY)}`;
    stats.textContent = `Peak ${peak[1]} at ${when} · ${raw.length} readings${view === 'month' ? ' · hourly averages' : ''}`;
  } else stats.textContent = '';
  // Summarize hours that haven't started yet (points sit mid-hour).
  const upcoming = later.filter(([m]) => m - 30 >= now);
  if (upcoming.length) {
    const busiest = upcoming.reduce((a, b) => b[1] > a[1] ? b : a), quietest = upcoming.reduce((a, b) => b[1] < a[1] ? b : a);
    const at = m => (view === 'today' ? '' : `${dayLabel(m)} `) + clock(m % DAY - 30);
    const forecast = `${start > now ? 'Expected' : 'Later'}: busiest ~${Math.round(busiest[1])} around ${at(busiest[0])}`
      + (quietest !== busiest ? `, quietest ~${Math.round(quietest[1])} around ${at(quietest[0])}` : '');
    stats.textContent = stats.textContent ? `${stats.textContent} · ${forecast}` : forecast;
  }
  if (!points.length && typical.length < 2 && later.length < 2) {
    box.replaceChildren(el('p', 'empty', 'No readings in this period.'));
    return;
  }
  const all = [...points, ...typical, ...later];
  const chart = frame(box, niceTop(Math.max(...all.map(p => p[1]))), { label: `Reported check-ins, ${crowdTitle(view, back, window_)}` });
  const axisEnd = Math.max(end, start + 60, later.length ? later.at(-1)[0] + 30 : 0);
  const x = m => chart.L + (m - start) / (axisEnd - start) * (chart.W - chart.L - chart.R);
  for (const [m, label] of axisTicks(view, start, axisEnd, chart.W)) chart.svg.append(svgText(x(m), chart.H - 6, label, { 'text-anchor': 'middle' }));
  if (view === 'week') for (let m = start + DAY; m < end; m += DAY) chart.svg.append(svgEl('line', { x1: x(m), x2: x(m), y1: chart.T, y2: chart.H - chart.B, class: 'grid' }));
  // Gaps longer than an hour (or two buckets) break the line instead of bridging it.
  const gap = view === 'month' ? 120 : 60;
  const runs = list => list.reduce((acc, point, i) => { if (!i || point[0] - list[i - 1][0] > gap) acc.push([]); acc.at(-1).push(point); return acc; }, []);
  const path = run => run.map(([m, v], i) => `${i ? 'L' : 'M'}${x(m).toFixed(1)},${chart.y(v).toFixed(1)}`).join(' ');
  for (const run of runs(typical)) if (run.length > 1) chart.svg.append(svgEl('path', { d: path(run), class: 'typical' }));
  if (later.length) {
    // Forecast: the typical curve right of now, shaded and drawn stronger via a clip at now.
    const clip = svgEl('clipPath', { id: 'crowd-ahead' });
    clip.append(svgEl('rect', { x: Math.max(0, x(now)), y: 0, width: chart.W, height: chart.H }));
    chart.svg.append(clip);
    for (const run of runs(view === 'today' ? typical : later)) if (run.length > 1 && run.at(-1)[0] > now) {
      chart.svg.append(svgEl('path', { d: `${path(run)} L${x(run.at(-1)[0])},${chart.y(0)} L${x(run[0][0])},${chart.y(0)} Z`, class: 'forecast-area', 'clip-path': 'url(#crowd-ahead)' }));
      chart.svg.append(svgEl('path', { d: path(run), class: 'forecast', 'clip-path': 'url(#crowd-ahead)' }));
    }
  }
  if (now >= start && now <= axisEnd && (ahead || later.length)) {
    chart.svg.append(svgEl('line', { x1: x(now), x2: x(now), y1: chart.T, y2: chart.H - chart.B, class: 'now' }));
    chart.svg.append(svgText(x(now), chart.T - 2, 'now', { 'text-anchor': 'middle', class: 'label now-label' }));
  }
  workoutMarkers(chart, x, crowd.sessions || [], { start, end: axisEnd, now, view });
  for (const run of runs(points)) {
    chart.svg.append(svgEl('path', { d: `${path(run)} L${x(run.at(-1)[0])},${chart.y(0)} L${x(run[0][0])},${chart.y(0)} Z`, class: 'area' }));
    chart.svg.append(svgEl('path', { d: path(run), class: 'line' }));
  }
  if (points.length && back === 0 && view !== 'month') {
    const [m, v] = points.at(-1);
    chart.svg.append(svgEl('circle', { cx: x(m), cy: chart.y(v), r: 4, class: 'dot' }));
  }
  const typicalAt = m => typical.find(([t]) => Math.floor(t / 60) === Math.floor(m / 60))?.[1];
  // Readings first, then the forecast hours past the last reading.
  const hover = points.length ? [...points, ...later.filter(([m]) => m > points.at(-1)[0])] : later.length ? later : typical;
  crosshair(chart, hover.map(([m]) => x(m)), index => {
    const [m, v] = hover[index];
    const reading = index < points.length;
    const time = view === 'month' ? `${clock(m % DAY - 30)}–${clock(m % DAY + 30)}` : clock(m % DAY);
    const title = view === 'today' ? (reading ? time : `${clock(m % DAY - 30)}–${clock(m % DAY + 30)}`) : `${dayLabel(m)} ${time}`;
    const rows = reading ? [[v, view === 'month' ? 'avg checked in' : 'checked in', 'today']] : [];
    const usual = typicalAt(m);
    if (usual !== undefined) rows.push([usual, `typical ${dateLabel(start, { weekday: 'long' })}`, 'typical']);
    else if (!reading) rows.push([v, 'expected', 'typical']);
    return { title, rows, y: chart.y(v) };
  });
}

/* Planned workouts as vertical lines like "now"; past/finished ones are quieter. Week/Month label
   with the initial only, and skip a label that would crowd the previous one. */
function workoutMarkers(chart, x, sessions, { start, end, now, view }) {
  const short = view === 'week' || view === 'month';
  let lastX = -Infinity;
  for (const { start: m, name, status } of sessions) {
    if (m < start || m > end) continue;
    const quiet = m < now || !['TENTATIVE', 'COMMITTED'].includes(status);
    const cls = `workout-mark${quiet ? ' quiet' : ''}`;
    chart.svg.append(svgEl('line', { x1: x(m), x2: x(m), y1: chart.T, y2: chart.H - chart.B, class: cls }));
    const label = short ? String(name).slice(0, 1) : name;
    if (x(m) - lastX < (short ? 10 : 36)) continue;
    lastX = x(m);
    // "now" and a session label at the same spot read "nowPush": the session wins, the line still marks now.
    if (now >= start && now <= end && Math.abs(x(m) - x(now)) < 36) chart.svg.querySelector('.now-label')?.remove();
    chart.svg.append(svgText(x(m), chart.T - 2, label, { 'text-anchor': 'middle', class: `label ${cls}` }));
  }
}

function renderGym(crowd) {
  const panel = document.querySelector('.gym-panel');
  const empty = !crowd.polling && !(crowd.series && crowd.series.length);
  if (panel) panel.hidden = empty;
  if (empty) { document.getElementById('polling-alert').hidden = true; return; }
  const health = crowd.health || { status: 'unknown' };
  document.getElementById('count').textContent = crowd.now ? crowd.now.count : '—';
  document.getElementById('count-time').textContent = crowd.now ? `${crowd.now.time} · ${ago(crowd.now.at)}` : 'No readings yet';
  const polling = document.getElementById('polling');
  const broken = crowd.polling && (health.status === 'stale' || health.status === 'failing');
  polling.textContent = !crowd.polling ? 'Polling off' : broken ? 'Not updating' : 'Every 15 min';
  polling.className = broken ? 'warn' : '';
  const alert = document.getElementById('polling-alert');
  alert.hidden = !broken;
  if (broken) alert.textContent = `Gym check-ins stopped updating ${ago(health.last_success_at)}${health.error ? ` (gym API: ${health.error})` : ''}. Crowd forecasts are going stale.`;
  renderAttendance(crowd);
}

function renderActivity(activity, today) {
  const list = document.getElementById('events');
  list.replaceChildren();
  if (!activity.length) list.append(el('p', 'empty', 'Nothing yet.'));
  // Repeats in a row collapse into one line ("Set logged ×3").
  const grouped = [];
  for (const event of activity) {
    const last = grouped.at(-1);
    if (last && last.text === event.text) last.count += 1;
    else grouped.push({ ...event, count: 1 });
  }
  for (const event of grouped.slice(0, 7)) {
    const row = el('div', 'event');
    row.append(el('time', '', event.day === today ? event.time : `${event.day} ${event.time}`), el('span', 'event-dot'), el('span', '', event.count > 1 ? `${event.text} ×${event.count}` : event.text));
    list.append(row);
  }
}

function startRest(node, until) {
  clearInterval(restTimer);
  let counting = false;
  const tick = () => {
    const left = Math.max(0, Math.ceil((Date.parse(until) - now()) / 1000));
    node.textContent = left ? `Rest ${Math.floor(left / 60)}:${String(left % 60).padStart(2, '0')}` : 'Rest over';
    // Buzz only when the rest runs out on screen, not when the page opens after it.
    if (!left) {
      clearInterval(restTimer);
      // Over: no −15s on a rest that's done; the logger comes into view for the set.
      node.closest('.resting')?.querySelector('.rest-actions')?.remove();
      if (counting) { haptic.done(); toast('Rest over · next set'); document.querySelector('.logger')?.scrollIntoView({ block: 'nearest', behavior: 'smooth' }); }
    }
    counting = left > 0;
  };
  tick();
  restTimer = setInterval(tick, 1000);
}

/* A number with − and + on either side: big targets for a sweaty thumb, and a tap on the number types
   it (decimal keypad, no spinner arrows). Every valid keystroke counts at once, so a main-button tap
   right after typing uses the typed number. `nullable`: emptying it means "the default" (null). */
function stepper(label, value, { step = 1, min = 0, unit = '', base = 90, nullable = false, decimal = false, onChange }) {
  const row = el('div', 'stepper');
  const input = el('input');
  // The keypad follows what the number can be (12.5 kg on a dumbbell stepped by 2), not the step.
  Object.assign(input, { type: 'text', inputMode: decimal || step % 1 ? 'decimal' : 'numeric', enterKeyHint: 'done', autocomplete: 'off',
    placeholder: nullable ? 'default' : '—' });
  input.setAttribute('aria-label', label);
  const show = v => { input.value = v === null || v === undefined ? '' : String(v); };
  show(value);
  const commit = v => {
    const whole = !decimal && step % 1 === 0;
    value = v === null ? null : Math.max(min, whole ? Math.round(v) : Math.round(v * 100) / 100);
    onChange(value);
  };
  const typed = () => {
    const text = input.value.trim().replace(',', '.');
    if (text === '') return nullable ? null : undefined;
    const number = Number(text);
    return Number.isFinite(number) ? number : undefined;
  };
  const button = (text, delta, name) => {
    const b = btn('step', text, null, { 'aria-label': `${name} ${label.toLowerCase()}` });
    // Tap: one step (on click, so a thumb that lands here to scroll changes nothing). Hold: keeps stepping,
    // so 100 → 120 kg is one press, not eight; moving the finger (a scroll) cancels it.
    holdToRepeat(b, () => {
      haptic.select();
      // A blank (the server's default) steps from `base`; going under the minimum of a nullable one blanks it.
      const next = value === null || value === undefined ? base : Number(value) + delta;
      commit(nullable && next < Math.max(min, step) ? null : next);
      show(value);
    });
    return b;
  };
  // Select on the next frame: select() right in focus pops iOS's cut/copy/paste bubble over the number.
  input.addEventListener('focus', () => requestAnimationFrame(() => input.setSelectionRange(0, input.value.length)));
  input.addEventListener('keydown', event => { if (event.key === 'Enter') input.blur(); });
  // What's in the box is what counts: emptied or under the minimum means "nothing yet", and the Log button
  // says what's missing. Never put back on blur: the blur comes from tapping Log, which would then log the
  // put-back value.
  const valid = v => (v === null ? nullable : v !== undefined && v >= min);
  input.addEventListener('input', () => {
    const v = typed();
    if (valid(v)) commit(v);
    else { value = null; onChange(null); }
  });
  input.addEventListener('change', () => {
    if (!valid(typed())) {
      // Not a number: say so (red flash, error buzz); the box empties and the button asks for it.
      row.classList.remove('invalid');
      void row.offsetWidth;
      row.classList.add('invalid');
      haptic.done(false);
    }
    show(value);
  });
  const field = el('label', 'step-value');
  field.append(input, el('span', '', unit));
  row.append(el('span', 'step-label', label), button('−', -step, 'Less'), field, button('+', step, 'More'));
  return row;
}

/* Small note at the bottom: what just happened. */
let toastTimer;
function toast(text, failed = false) {
  const node = document.getElementById('toast');
  node.textContent = text;
  node.classList.toggle('failed', failed);
  node.hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => { node.hidden = true; }, 4500);
}

/* A coach button from the app: the server runs it like a tap in the chat (`coach::app_tap`), and the bot
   moves the chat's card on as well. A button the workout has moved past is refused and the view refreshes. */
async function coachTap(data) {
  return send('/api/coach', { data }, body => body?.ack);
}

/* POST, then a fresh state. Buttons and the main button wait meanwhile; the outcome buzzes and toasts. */
let sending = false;
async function send(url, payload, said) {
  // One at a time: a double tap on the main button would otherwise log the set twice.
  if (sending) return false;
  sending = true;
  let ok = false;
  document.activeElement?.blur?.();
  if (liveAction) { liveAction.busy = true; syncMain(); }
  tg?.MainButton.showProgress();
  document.querySelectorAll('.focus button').forEach(b => { b.disabled = true; });
  try {
    // No connection (a dead zone): say what didn't happen, not the browser's "Failed to fetch".
    const response = await fetch(url, { method: 'POST', headers: apiHeaders({ 'Content-Type': 'application/json' }), body: JSON.stringify(payload) })
      .catch(() => { throw new Error('No connection. Check the last set before trying again.'); });
    const body = await response.json().catch(() => null);
    if (!response.ok) throw new Error(body?.error?.message?.split('\n')[0] || 'Didn\'t go through. Try again.');
    ok = true;
    haptic.done();
    const text = said(body);
    if (text) toast(text);
  } catch (error) {
    haptic.done(false);
    toast(error.message, true);
  } finally {
    tg?.MainButton.hideProgress();
    rendered = '';
    sending = false;
    // Offline the refresh fails too and nothing redraws: give the buttons back so "try again" can be tapped.
    if (!await refresh()) {
      document.querySelectorAll('.focus button').forEach(b => { b.disabled = false; });
      if (liveAction) liveAction.busy = false;
      syncMain();
    }
    // The card moved on (next set, rest, next exercise): bring its top into view.
    const focus = document.getElementById('focus');
    if (focus.getBoundingClientRect().top < 0) focus.scrollIntoView({ block: 'start' });
  }
  return ok;
}

// Chat labels carry emoji (✅ ⏭ 🔄) that some phones lack; the app shows the words.
const label = text => text.replace(/^[^\p{L}\p{N}+−-]+/u, '');

// Plates per side for a barbell weight on a 20 kg bar: "20 + 10 + 2.5". Empty when it doesn't add up.
function plates(weight) {
  if (isLb()) return '';
  let left = (weight - 20) / 2;
  if (left <= 0) return '';
  const out = [];
  for (const plate of [25, 20, 15, 10, 5, 2.5, 1.25]) while (left >= plate - 1e-9) { out.push(plate); left -= plate; }
  return left > 1e-9 ? '' : out.join(' + ');
}

// What the logger shows, kept while the same set is on screen so a refresh doesn't undo a change.
const logger = { key: null, weight: null, reps: null, seconds: null, meters: null, fixing: false };

// Estimated 1-rep max (Epley) to the nearest 0.5 kg, as the server computes it (`state::one_rep_max`).
const oneRepMax = (weight, reps) => reps > 1 ? Math.round(weight * (1 + reps / 30) * 2) / 2 : weight;
// The Progress series of the exercise on screen (its plan exercise id), if it has history.
const progressOf = active => {
  const id = state?.workout?.exercises.find(e => e.id === active?.id)?.exercise_id;
  return state?.insights.progress.find(s => s.id === id);
};

// Steps the gym's weights come in: barbell plates in pairs (2.5), dumbbells by 2, light stacks by 1.
const weightStep = (equipment, weight) => isLb() ? 5 : equipment === 'Barbell' ? 2.5 : equipment === 'Dumbbell' ? 2 : weight >= 20 ? 2.5 : 1;

/* The set logger: reps × weight, a time or a distance, starting from the chat card's suggestion. Logging
   is the main button (Telegram's, or the page's own in a browser). Fixing, it corrects `last` (its own
   exercise's units, which may not be the current one's). `active` is null when only fixing (a finished
   workout). */
function renderLogger(focus, live, active, last) {
  const fixing = Boolean(logger.fixing && last);
  const spec = fixing ? { ...last, measure: last.seconds ? 'time' : last.meters ? 'distance' : 'reps', reps_only: !last.weight } : live.logger;
  const equipment = fixing ? last.equipment : live.equipment;
  const key = fixing ? `fix:${last.id}` : `${active.id}:${active.set_number}:${active.set_type}`;
  if (logger.key !== key) Object.assign(logger, { key, weight: spec.weight !== null && spec.weight !== undefined ? toDisplay(spec.weight) : null, reps: spec.reps ?? null, seconds: spec.seconds ?? null, meters: spec.meters ?? null });
  const box = el('div', `logger${fixing ? ' fixing' : ''}`);
  if (fixing) box.append(el('p', 'logger-note', `Fixing ${last.exercise} · ${last.text}`));
  const measure = spec.measure;
  let words;
  if (measure === 'time') {
    // Minutes for cardio (and an open time), seconds for a plank.
    const long = (spec.seconds ?? 1200) >= 120;
    box.append(stepper(long ? 'Time' : 'Seconds', logger.seconds === null ? null : long ? logger.seconds / 60 : logger.seconds,
      { step: long ? 1 : 5, min: long ? 1 : 5, base: long ? 20 : 30, unit: long ? 'min' : 's', decimal: long,
        onChange: v => { logger.seconds = v === null ? null : Math.round(long ? v * 60 : v); refreshLabel(); } }));
    words = () => logger.seconds ? duration(logger.seconds) : null;
  } else if (measure === 'distance') {
    const km = (spec.meters ?? 1000) >= 1000;
    box.append(stepper('Distance', logger.meters === null ? null : km ? logger.meters / 1000 : logger.meters,
      { step: km ? 0.1 : 50, min: km ? 0.1 : 50, base: km ? 2 : 400, unit: km ? 'km' : 'm', decimal: km,
        onChange: v => { logger.meters = v === null ? null : Math.round(km ? v * 1000 : v); refreshLabel(); } }));
    words = () => logger.meters ? (logger.meters >= 1000 ? `${logger.meters / 1000} km` : `${logger.meters} m`) : null;
  } else {
    // Bodyweight hides the weight, except where weight is added (dip belt), even at 0.
    if (!spec.reps_only || spec.added || logger.weight) {
      box.append(stepper(spec.added ? 'Added' : 'Weight', logger.weight, { step: weightStep(equipment, logger.weight), base: 20, unit: spec.unit, decimal: true, min: spec.added ? 0 : 0.5,
        onChange: v => { logger.weight = v; refreshLabel(); } }));
      box.plates = el('p', 'plates');
      box.append(box.plates);
    }
    if (!spec.added && (spec.unit === 'kg' || spec.unit === 'lb')) { box.best = el('p', 'best'); }
    box.append(stepper(spec.per_side ? 'Reps / side' : 'Reps', logger.reps, { min: 1, base: 8, unit: 'reps', onChange: v => { logger.reps = v; refreshLabel(); } }));
    if (box.best) box.append(box.best);
    words = () => {
      // Added weight: 0 is an unweighted set, an empty box is missing. A lift needs a weight.
      if (!logger.reps || (spec.added ? logger.weight === null && !spec.reps_only : !spec.reps_only && !logger.weight)) return null;
      if (!logger.weight) return `${logger.reps} reps`;
      return `${logger.reps} × ${spec.added ? '+' : ''}${logger.weight} ${spec.unit}`;
    };
  }
  const submit = el('button', 'save log-button');
  submit.type = 'button';
  const missing = () => measure !== 'reps' ? measure : !logger.reps && (spec.reps_only || logger.weight) ? 'reps' : 'weight';
  const run = () => {
    // Nothing to log yet (a new exercise's weight, an open time): say what's missing instead of sending it.
    if (!words()) { toast(`Enter the ${missing()} first`, true); haptic.done(false); return; }
    if (fixing) {
      const fix = measure === 'time' ? { minutes: logger.seconds / 60 } : measure === 'distance' ? { meters: logger.meters } : { weight: toKg(logger.weight || 0), reps: logger.reps };
      logger.fixing = false;
      send('/api/set_edit', { set_id: last.id, ...fix }, () => `Fixed: ${words()}`);
      return;
    }
    const data = measure === 'time' ? `gc:time:${live.ref}:${logger.seconds}` : measure === 'distance' ? `gc:dist:${live.ref}:${logger.meters}` : `gc:log:${live.ref}:${toKg(logger.weight || 0)}:${logger.reps}`;
    coachTap(data);
  };
  function refreshLabel() {
    const what = words();
    // The set number changes with every log, so the button itself shows the last tap went through.
    const set = active && active.sets > 1 ? `set ${active.set_number} · ` : '';
    const text = !what ? `Enter the ${missing()}` : fixing ? `Fix to ${what}` : `Log ${set}${what}`;
    submit.textContent = text.charAt(0).toUpperCase() + text.slice(1);
    if (box.plates) box.plates.textContent = equipment === 'Barbell' && plates(logger.weight) ? `Each side: ${plates(logger.weight)}` : '';
    if (box.best) {
      // About to beat the best estimated 1RM: say so before the set, not only in the chat's confetti after.
      const best = Math.max(0, ...(progressOf(active)?.points || []).map(p => p.e1rm));
      const next = what ? oneRepMax(toKg(logger.weight || 0), logger.reps || 0) : 0;
      box.best.textContent = !fixing && best && next > best ? `New best: ≈ ${kgs(next)} 1RM (was ${kgs(best)})` : '';
    }
    liveAction = { text: submit.textContent, run };
    syncMain();
  }
  submit.addEventListener('click', run);
  box.append(submit);
  if (fixing) {
    const cancel = el('button', 'link', 'Cancel');
    cancel.type = 'button';
    cancel.addEventListener('click', () => { logger.fixing = false; logger.key = null; rerender(); });
    box.append(cancel);
  }
  focus.append(box);
  refreshLabel();
}

// Draw the current state again (after a local change such as opening the fixer).
const rerender = () => { rendered = ''; render(state); };

/* "Last set 9 × 87.5 kg · Fix": naming the exercise when it isn't the one on screen. Hidden while fixing. */
function lastLine(last, activeId) {
  const line = el('p', 'subtitle last');
  line.append(`Last set ${last.workout_exercise_id === activeId ? '' : `(${last.exercise}) `}${last.text} `);
  const fix = el('button', 'link', 'Fix');
  fix.type = 'button';
  fix.addEventListener('click', () => { logger.fixing = true; logger.key = null; rerender(); });
  line.append(fix);
  return line;
}

function actionButton(b, primary = false) {
  const button = el('button', primary ? 'save log-button' : 'chip', label(b.text));
  button.type = 'button';
  button.addEventListener('click', () => coachTap(b.data));
  return button;
}

/* Live workout: what to do now, entered and logged right here. The buttons are the chat card's own
   (same effect, same words), and every step shows up in the chat too. */
let queueActiveId = null;
function scrollQueueToCurrent(queue, activeId, prevScroll = null) {
  if (!queue) return;
  if (activeId && queueActiveId === activeId && prevScroll !== null) {
    queue.scrollLeft = prevScroll;
    return;
  }
  const current = queue.querySelector('.exercise.current');
  if (!current || queue.scrollWidth <= queue.clientWidth) return;
  const qRect = queue.getBoundingClientRect();
  const iRect = current.getBoundingClientRect();
  const target = queue.scrollLeft + (iRect.left - qRect.left) - (queue.clientWidth - iRect.width) / 2;
  queue.scrollLeft = Math.max(0, Math.min(target, queue.scrollWidth - queue.clientWidth));
  queueActiveId = activeId;
}

function renderWorkout(focus, workout, prevQueueScroll = null) {
  const active = workout.active;
  const live = workout.live || { buttons: [] };
  const buttons = live.buttons;
  const done = workout.exercises.filter(e => e.status === 'COMPLETED').length;
  const heading = el('div', 'section-heading');
  heading.append(el('span', '', `${workout.template} · exercise ${Math.min(done + 1, workout.exercises.length)} of ${workout.exercises.length}`), el('span', '', `Finish ~${workout.eta}`));
  focus.append(heading);
  liveAction = null;
  if (!active) {
    // Only machines that were taken are left; the chat asks the same.
    focus.append(el('h2', 'title', live.waiting ? `Only ${live.waiting} left` : 'Wrapping up'));
    if (live.waiting) focus.append(el('p', 'subtitle', 'It was taken earlier. Free now?'));
    const actions = el('div', 'live-actions');
    buttons.forEach((b, i) => actions.append(actionButton(b, i === 0)));
    if (buttons[0]) liveAction = { text: label(buttons[0].text), run: () => coachTap(buttons[0].data) };
    focus.append(actions);
    if (live.swap) renderSwap(focus, live.swap, true);
  } else {
    const warmup = active.set_type === 'WARMUP';
    const head = el('div', 'live-head');
    const titles = el('div');
    titles.append(el('h2', 'title', active.name), el('p', 'subtitle', `${warmup ? 'Warm-up' : `Set ${active.set_number} of ${active.sets}`} · ${live.target}`));
    // The last set, with a way to fix a mistyped one.
    if (workout.last && !logger.fixing) titles.append(lastLine(workout.last, active.id));
    const pose = el('button', 'pose');
    pose.type = 'button';
    pose.setAttribute('aria-label', `${active.name}: details`);
    pose.append(thumb(workout.exercises.find(e => e.id === active.id)?.svg_url));
    const current = workout.exercises.find(e => e.id === active.id);
    pose.addEventListener('click', () => current && openExercise({ id: current.exercise_id, name: current.name, svg_url: current.svg_url }));
    head.append(titles, pose);
    focus.append(head);
    const used = new Set();
    buttons.filter(b => /^gc:(cut|skip):/.test(b.data)).forEach(b => used.add(b));
    if (workout.rest_until && Date.parse(workout.rest_until) > now()) {
      // Resting: the countdown and the chat's ways to shorten it. The logger below is for the set after.
      const rest = el('div', 'status resting');
      const time = el('strong');
      // A timer, not a live region: a reader isn't read every second; "Rest over" arrives as a toast.
      time.setAttribute('role', 'timer');
      rest.append(time);
      const actions = el('div', 'rest-actions');
      for (const b of buttons.filter(b => /^gc:(cut|skip):/.test(b.data))) { used.add(b); actions.append(actionButton(b)); }
      rest.append(actions);
      startRest(time, workout.rest_until);
      focus.append(rest);
    }
    if (warmup && !logger.fixing) {
      // Warm-up: done or skipped, one tap each.
      const actions = el('div', 'live-actions');
      buttons.filter(b => /^gc:(warm|nowarm):/.test(b.data)).forEach((b, i) => {
        used.add(b);
        actions.append(actionButton(b, i === 0));
        if (i === 0) liveAction = { text: label(b.text), run: () => coachTap(b.data) };
      });
      focus.append(actions);
    } else {
      buttons.filter(b => /^gc:(log|time|dist):/.test(b.data)).forEach(b => used.add(b));
      renderLogger(focus, live, active, workout.last);
    }
    // Machine taken, before the first set: swap picker + "Do it later" / "Skip".
    if (live.swap && !logger.fixing) {
      buttons.filter(b => /^gc:(later|next):/.test(b.data) && (!current?.done || b.data.startsWith('gc:later:'))).forEach(b => used.add(b));
      renderSwap(focus, live.swap, false);
    }
    const rest = buttons.filter(b => !used.has(b));
    if (rest.length && !logger.fixing) {
      const actions = el('div', 'live-actions');
      rest.forEach(b => actions.append(actionButton(b)));
      focus.append(actions);
    }
  }
  if (freshState && pendingSwapRef) {
    const matches = live.swap?.ref === pendingSwapRef;
    pendingSwapRef = null;
    history.replaceState(null, '', `${location.pathname}${location.hash}`);
    if (matches) openSwapPicker(live.swap);
    else {
      closeAfterSwap = false;
      toast('That exercise has moved on.');
    }
  }
  const queue = el('div', 'queue');
  for (const exercise of workout.exercises) {
    const item = el('button', `exercise ${dataClass('status', exercise.status)}${exercise.id === active?.id ? ' current' : ''}`);
    item.type = 'button';
    item.append(thumb(exercise.svg_url), el('span', '', exercise.name), el('small', '', `${exercise.done}/${exercise.sets}`));
    item.setAttribute('aria-label', `${exercise.name}, ${exercise.done} of ${exercise.sets} sets${exercise.id === active?.id ? ', now' : ''}`);
    // Its details, and "Do it now" for one still to do (a machine just came free).
    item.addEventListener('click', () => openExercise({ id: exercise.exercise_id, name: exercise.name, svg_url: exercise.svg_url, now: live.queue?.[exercise.id] }));
    queue.append(item);
  }
  focus.append(queue);
  scrollQueueToCurrent(queue, active?.id ?? null, prevQueueScroll);
  // The rest of the app, one tap away; the tab bar steps aside mid-workout in Telegram.
  const more = el('nav', 'live-more');
  for (const [tab, name] of [['progress', 'Progress'], ['history', 'History'], ['exercises', 'Exercises'], ['memory', 'Settings']]) {
    const link = el('button', 'link', name);
    link.type = 'button';
    link.addEventListener('click', () => goTab(tab));
    more.append(link);
  }
  const end = el('button', 'link danger', 'End workout');
  end.type = 'button';
  end.addEventListener('click', () => {
    const ask = 'End this workout now and save logged sets?';
    const endData = `gc:end:${String(workout.id || '').slice(0, 8)}`;
    if (tgHas('6.2')) tg.showConfirm(ask, ok => ok && coachTap(endData));
    else if (window.confirm(ask)) coachTap(endData);
  });
  more.append(end);
  focus.append(more);
  syncMain();
}

/* Machine taken: open the tiered swap picker sheet, or defer / skip right from the live card. */
let pendingSwapRef = new URLSearchParams(location.search).get('swap');
let closeAfterSwap = Boolean(pendingSwapRef);

function renderSwap(focus, swap, waitingOnly) {
  const row = el('div', 'live-actions swap-bar');
  row.append(btn('chip swap-open', waitingOnly ? 'Swap for another exercise' : 'Swap exercise', () => {
    haptic.select();
    closeAfterSwap = false;
    openSwapPicker(swap);
  }));
  if (!waitingOnly) {
    if (swap.later) row.append(actionButton({ text: 'Do it later', data: swap.later }));
    else if (swap.skip) row.append(actionButton({ text: 'Skip', data: swap.skip }));
  }
  focus.append(row);
}

function renderNext(focus, next) {
  const heading = el('div', 'section-heading');
  // "Leave 17:35" only means something today; another day just says when.
  const when = next.today ? `Today ${next.when.split(' ')[1]}` : next.when;
  heading.append(el('span', '', `Next · ${when}`), el('span', '', next.today ? `Leave ${next.leave}` : ''));
  focus.append(heading, el('h2', 'title', next.template));
  // At the gym: start it here, the same as the reminder's Start button.
  if (next.begin) {
    const start = el('button', 'save log-button', `Start ${next.template}`);
    start.type = 'button';
    const run = () => coachTap(next.begin);
    start.addEventListener('click', run);
    liveAction = { text: `Start ${next.template}`, run };
    focus.append(start);
  }
  const crowd = crowdLabel(next);
  if (crowd) focus.append(el('p', 'subtitle', next.crowd && next.count ? `${next.crowd} · ~${next.count} people expected` : `${crowd} expected`));
  const list = el('ol', 'plan');
  for (const exercise of next.exercises) {
    const row = el('li');
    const button = el('button');
    button.type = 'button';
    const text = el('div');
    text.append(el('strong', '', exercise.name), el('span', '', exercise.time ? (exercise.sets > 1 ? `${exercise.sets} × ${exercise.time}` : exercise.time) : exercise.sets > 1 ? `${exercise.sets} × ${exercise.target}` : exercise.target));
    button.append(thumb(exercise.svg_url), text, el('em', '', exercise.last ? `Last ${exercise.last}` : ''));
    button.addEventListener('click', () => openExercise({ id: exercise.id }));
    row.append(button);
    list.append(row);
  }
  focus.append(list);
  const startPlans = state?.plans || state?.start_templates;
  if (!next.begin && startPlans?.length) renderStartPicker(focus, startPlans);
}

function renderStartPicker(focus, plans) {
  const box = el('details', 'swap start-picker');
  box.append(el('summary', '', 'Start a workout now'));
  const actions = el('div', 'live-actions');
  for (const plan of plans) {
    const b = el('button', 'chip', `Start ${plan.name}`);
    b.type = 'button';
    b.addEventListener('click', () => send('/api/coach', { start_template: plan.id }, body => body?.ack || `Started ${plan.name}`));
    actions.append(b);
  }
  box.append(actions);
  focus.append(box);
}

/* A workout finished in the last 3 hours: its numbers, and "how busy was it?" until rated (the same
   buttons the chat's summary has). */
function renderFinished(focus, workout, next) {
  const heading = el('div', 'section-heading');
  heading.append(el('span', '', `Done · ${workout.label}`), el('span', '', next ? `Next ${next.template} ${next.when}` : ''));
  focus.append(heading, el('h2', 'title', `${workout.template} done`));
  const work = [`${workout.minutes} min`, workout.sets && `${workout.sets} sets`, workout.volume && tonnes(workout.volume)].filter(Boolean).join(' · ');
  focus.append(el('p', 'subtitle', work));
  if (workout.prs.length) focus.append(el('p', 'records', `New best: ${workout.prs.join(', ')}`));
  // The workout's last set can still be fixed here: a typo on the final set is common.
  if (workout.last && !logger.fixing) focus.append(lastLine(workout.last, null));
  if (workout.last && logger.fixing) renderLogger(focus, null, null, workout.last);
  if (workout.rate.length && !logger.fixing) {
    focus.append(el('h3', 'ask', 'How busy was the gym?'));
    const actions = el('div', 'live-actions');
    workout.rate.forEach(b => actions.append(actionButton(b)));
    focus.append(actions);
  }
}

/* Nothing planned: where the week stands, and the chat to plan more. */
function renderNothing(focus, data) {
  if (data.setup_done === false) {
    focus.append(el('h2', 'title', 'Finish setup in Telegram'));
    focus.append(el('p', 'subtitle', 'Answer a few quick questions in the chat so gymclaw can build your plan.'));
  } else if (data.insights) {
    const k = data.insights.kpis;
    focus.append(el('h2', 'title', 'Nothing planned'));
    focus.append(el('p', 'subtitle', `${k.this_week ?? 0} of ${data.insights.target} sessions this week${data.history?.[0] ? ` · last: ${data.history[0].template}, ${data.history[0].label}` : ''}`));
    focus.append(el('p', 'subtitle', 'Tell gymclaw in the chat when you want to train, and it plans the session.'));
  } else {
    focus.append(el('h2', 'title', 'Nothing planned'));
  }
  const startPlans = data.plans || data.start_templates;
  if (data.setup_done !== false && startPlans?.length) renderStartPicker(focus, startPlans);
  if (tg) {
    const chat = el('button', 'chip', 'Back to the chat');
    chat.type = 'button';
    chat.addEventListener('click', () => tg.close());
    focus.append(chat);
  }
}

function renderToday(data) {
  // A background refresh (the ETA ticks every minute) mustn't close the keypad mid-number: while a field
  // on the card has focus, the card waits and redraws when it's left.
  // Redrawing on blur would replace the button whose tap caused the blur, and the tap would be lost; the
  // next poll (3 s) or the action's own refresh draws it instead.
  if (document.getElementById('focus').contains(document.activeElement) && document.activeElement.tagName === 'INPUT') {
    rendered = '';
    return;
  }
  renderWeek(data.days, data.range);
  renderGym(data.crowd);
  renderActivity(data.activity, data.days[0]?.name);
  const focus = document.getElementById('focus');
  const prevQueue = focus.querySelector('.queue');
  const prevQueueScroll = prevQueue ? prevQueue.scrollLeft : null;
  focus.replaceChildren();
  clearInterval(restTimer);
  liveAction = null;
  const finished = !data.workout && data.history?.[0] && now() - Date.parse(data.history[0].finished_at) < 3 * 3600e3 ? data.history[0] : null;
  // Mid-workout a phone shows just the workout (styles.css); before a session its card is the dark one.
  document.getElementById('tab-today').classList.toggle('live', Boolean(data.workout));
  // A main button on the card (the set, or fixing the last one): the tab bar steps aside in Telegram.
  document.documentElement.classList.toggle('live-mode', Boolean(data.workout || (finished && logger.fixing)) && activeTab() === 'today');
  focus.classList.toggle('next', !data.workout && !finished && Boolean(data.next));
  if (data.workout) renderWorkout(focus, data.workout, prevQueueScroll);
  else {
    queueActiveId = null;
    if (finished) renderFinished(focus, finished, data.next);
    else if (data.next) renderNext(focus, data.next);
    else renderNothing(focus, data);
  }
  syncMain();
}

// A timed set's length: '25 min', '45 s', '1 min 30 s'.
const duration = seconds => [[Math.floor(seconds / 3600), 'h'], [Math.floor(seconds % 3600 / 60), 'min'], [seconds % 60, 's']]
  .filter(([n]) => n).map(([n, unit]) => `${n} ${unit}`).join(' ') || '0 s';

/* Runs one gymclaw tool (the server allows a few), then reloads the state; true if that reload
   worked. A refused call throws with the domain's message, e.g. why a plan edit is invalid. */
async function toolCall(tool, args) {
  const response = await fetch(`/api/${tool}`, { method: 'POST', headers: apiHeaders({ 'Content-Type': 'application/json' }), body: JSON.stringify(args) });
  if (!response.ok) {
    const body = await response.json().catch(() => null);
    // The first line is the reason; the rest is retry advice for the agent.
    throw new Error(body?.error?.message?.split('\n')[0] || `${tool} failed`);
  }
  return refresh();
}


/* Lazy loader for secondary tabs and detail/swap sheets (web/extra.js). */
let extraPromise = null;
function loadExtra() {
  if (window.__extra) return Promise.resolve(window.__extra);
  if (!extraPromise) {
    extraPromise = new Promise((resolve, reject) => {
      const s = document.createElement('script');
      s.src = document.querySelector('main')?.dataset.extra || '/extra.js';
      s.onload = () => resolve(window.__extra);
      s.onerror = reject;
      document.body.append(s);
    });
  }
  return extraPromise;
}
const openExercise = of => loadExtra().then(x => x.openExercise(of));
const openSwapPicker = swap => loadExtra().then(x => x.openSwapPicker(swap));

/* ---------- Shell ---------- */

const TABS = ['today', 'progress', 'history', 'exercises', 'memory'];
let currentTab = (() => {
  const hashTab = location.hash.slice(1);
  if (TABS.includes(hashTab)) return hashTab;
  try {
    const saved = sessionStorage.getItem('gymclaw_tab');
    if (TABS.includes(saved)) return saved;
  } catch { /* private mode */ }
  return 'today';
})();

function activeTab() {
  if (!tgInitData) {
    const hashTab = location.hash.slice(1);
    if (TABS.includes(hashTab)) currentTab = hashTab;
  }
  return currentTab;
}

function showTab() {
  const tab = activeTab();
  document.querySelectorAll('.tabs button').forEach(button => button.toggleAttribute('aria-current', button.dataset.tab === tab));
  document.querySelectorAll('.tab').forEach(section => { section.hidden = section.id !== `tab-${tab}`; });
  hideTip();
  syncBack();
  syncMain();
  // Today decides it (renderToday); any other tab has its tab bar.
  if (tab !== 'today') {
    document.documentElement.classList.remove('live-mode');
    queueActiveId = null;
  }
  // The browser's title line names the tab; in Telegram it's hidden.
  document.querySelector('h1').textContent = { today: 'Today', progress: 'Progress', history: 'History', exercises: 'Exercises', memory: 'Settings' }[tab];
  if (!state) return;
  // Charts measure their container, so draw a tab only once it's visible.
  if (tab === 'today') {
    renderToday(state);
  } else if (!window.__extra) {
    loadExtra().then(() => { if (activeTab() === tab && state) showTab(); });
    return;
  } else {
    const x = window.__extra;
    if (tab === 'progress' && state.insights) x.renderInsights(state);
    if (tab === 'history' && state.history) x.renderHistory(state.history);
    if (tab === 'exercises' && state.plans) x.renderExercises();
    if (tab === 'memory' && state.memory) { x.renderSettings(state); x.renderMemory(state.memory); x.renderExtensions(state.extensions); }
  }
  pruneImgObserver();
}

let rendered = '';
let stateTag = null; // ETag of the full /api/state on screen; null once anything else is merged in
function render(data, checkedAt = null, tag = null) {
  mergePreviews(data.previews);
  const zone = { timeZone: data.timezone, hour: '2-digit', minute: '2-digit', hour12: false };
  const stamp = checkedAt ? new Date(checkedAt) : new Date(data.captured_at);
  document.getElementById('updated').textContent = `Updated ${stamp.toLocaleTimeString('en-GB', zone)}`;
  // Auto-refresh mostly returns the same data: then only the time changes, and open rows, the
  // tooltip and the scroll position stay as they are. A full state compares by ETag, others by content.
  if (tag) {
    if (tag === stateTag) return;
    rendered = '';
  } else {
    const content = JSON.stringify({ ...data, captured_at: null });
    if (content === rendered) return;
    rendered = content;
  }
  stateTag = tag;
  state = data;
  showTab();
}

function showLoadError(expired = false) {
  const banner = document.getElementById('load-error');
  const msg = expired
    ? 'Session expired — close and reopen Gym to refresh. '
    : "Can't reach gymclaw right now; showing what it last said. ";
  if (banner.firstChild?.nodeType === Node.TEXT_NODE) banner.firstChild.textContent = msg;
  banner.hidden = false;
}

function saveTodayCache(data) {
  try {
    if (!data?.days || !data?.crowd) return;
    const nowMin = data.crowd.local_now;
    const cutoff = nowMin - 2 * DAY;
    const series = (data.crowd.series || []).filter(([m]) => m >= cutoff);
    const typical = data.crowd.typical || typicalDay(data.crowd.series || [], dayStart(nowMin));
    const sessions = (data.crowd.sessions || []).filter(s => s.start >= cutoff && s.start <= nowMin + 7 * DAY);
    const start_templates = data.start_templates || (data.plans ? data.plans.map(p => ({ id: p.id, name: p.name })) : undefined);
    const slim = {
      captured_at: data.captured_at,
      timezone: data.timezone,
      unit: data.unit,
      setup_done: data.setup_done,
      range: data.range,
      days: data.days,
      next: data.next,
      workout: data.workout,
      activity: data.activity,
      previews: data.previews,
      start_templates,
      crowd: { ...data.crowd, series, typical, sessions },
    };
    localStorage.setItem('today', JSON.stringify(slim));
  } catch { /* private mode */ }
}

let failures = 0;
let freshState = false;
let stateInflating = null;
async function refresh() {
  if (stateInflating) return stateInflating;
  stateInflating = (async () => {
  try {
    const response = await fetch('/api/state', { headers: apiHeaders(), cache: 'no-cache' });
    if (response.status === 401) {
      showLoadError(true);
      return false;
    }
    if (!response.ok) throw new Error('State unavailable');
    const checkedAt = response.headers.get('Date') || Date.now();
    const tag = response.headers.get('ETag');
    // The usual poll changed nothing: skip parsing and saving ~1 MB of JSON.
    const same = Boolean(tag) && tag === stateTag && Boolean(state?.plans);
    const text = same ? null : await response.text();
    const data = same ? state : JSON.parse(text);
    freshState = true;
    render(data, checkedAt, tag);
    if (pendingSwapRef) {
      const swap = data.workout?.live?.swap;
      const matches = swap?.ref === pendingSwapRef;
      pendingSwapRef = null;
      history.replaceState(null, '', `${location.pathname}${location.hash}`);
      if (matches) openSwapPicker(swap);
      else {
        closeAfterSwap = false;
        toast(data.workout ? 'That exercise has moved on.' : 'That workout has ended.');
      }
    }
    failures = 0;
    document.getElementById('load-error').hidden = true;
    if (!same) {
      try {
        // The tag goes last, so a half-finished save never pairs it with other data.
        localStorage.removeItem('stateTag');
        localStorage.setItem('state', text);
        if (tag) localStorage.setItem('stateTag', tag);
        saveTodayCache(data);
      } catch { /* private mode: no instant paint next time */ }
    }
    return true;
  } catch {
    // One missed poll is noise (a lift, a lift's dead zone); two in a row are worth saying.
    failures += 1;
    if (failures >= 2 || !state) showLoadError(false);
    return false;
  } finally {
    stateInflating = null;
  }
  })();
  return stateInflating;
}
// Paint the last state at once: on Today parse the tiny ~5 KB `today` cache instead of ~1 MB of full
// state so warm reopens paint in <1 ms on the main thread; fall back to full `state` for other tabs.
try {
  const cachedToday = activeTab() === 'today' ? JSON.parse(localStorage.getItem('today') || 'null') : null;
  if (cachedToday) {
    render(cachedToday);
  } else {
    const cached = JSON.parse(localStorage.getItem('state') || 'null');
    if (cached) render(cached, null, localStorage.getItem('stateTag'));
  }
} catch { /* nothing cached */ }
if (!state) showTab();

/* Close the exercise sheet (×, backdrop, Esc, Telegram's back button), asking first if a plan edit
   isn't saved. */
function closeSheet() {
  const dialog = document.getElementById('ex-detail');
  if (!dirtyForm) return dialog.close();
  const ask = 'Discard the unsaved plan change?';
  if (tgHas('6.2')) tg.showConfirm(ask, ok => ok && dialog.close());
  else if (window.confirm(ask)) dialog.close();
}

/* Switch tabs. The hash names the tab (a reload stays put) but adds no history entry, so the phone's back
   gesture leaves the app instead of stepping through every tab visited. */
function goTab(tab) {
  if (activeTab() === tab) return;
  haptic.select();
  currentTab = tab;
  try { sessionStorage.setItem('gymclaw_tab', tab); } catch { /* private mode */ }
  // Never overwrite location.hash inside Telegram: `#tgWebAppData=...` lives there, and clobbering it
  // causes Telegram Desktop reloads to lose initData and fail auth with 401.
  if (!tgInitData) history.replaceState(null, '', `#${tab}`);
  if (tab !== 'today' && !state?.plans) {
    // Hydrate from cached full state immediately if available while refreshing in the background.
    try {
      const cached = JSON.parse(localStorage.getItem('state') || 'null');
      if (cached) render(cached, null, localStorage.getItem('stateTag'));
    } catch { /* nothing cached */ }
    refresh();
  }
  showTab();
  // Like any app's tab bar: a tab opens at its top.
  window.scrollTo(0, 0);
}
document.querySelectorAll('.tabs button').forEach(button => button.addEventListener('click', () => goTab(button.dataset.tab)));
// The exercise sheet closes with ×, the backdrop, Esc or Telegram's back button; an unsaved edit goes with it.
document.getElementById('ex-detail').addEventListener('close', () => { clearDirty(); syncBack(); });
// In Telegram the client downloads the CSV itself; a download link in its web view does nothing on iOS.
document.getElementById('export').addEventListener('click', event => {
  const url = new URL('/export.csv', location.href);
  if (tgInitData) url.searchParams.set('init_data', tgInitData);
  if (!tgHas('8.0')) { if (tgInitData) event.currentTarget.href = url.href; return; }
  event.preventDefault();
  tg.downloadFile({ url: url.href, file_name: 'gymclaw-sets.csv' });
});
window.addEventListener('hashchange', showTab);
// A tap on the dimmed backdrop (the dialog itself, outside its sheet) closes it.
document.getElementById('ex-detail').addEventListener('click', event => { if (event.target === event.currentTarget) closeSheet(); });
document.getElementById('ex-detail').addEventListener('cancel', event => { event.preventDefault(); closeSheet(); });
let resizeTimer;
window.addEventListener('resize', () => { clearTimeout(resizeTimer); resizeTimer = setTimeout(showTab, 150); });
window.addEventListener('load', () => {
  const activeId = state?.workout?.active?.id ?? null;
  if (activeTab() === 'today' && activeId && queueActiveId !== activeId) {
    scrollQueueToCurrent(document.querySelector('#focus .queue'), activeId);
  }
});
document.querySelectorAll('.crowd-nav .segmented button').forEach(button => button.addEventListener('click', () => {
  haptic.select();
  crowdView.view = button.dataset.view; crowdView.back = 0;
  if (!state?.plans && (crowdView.view === 'week' || crowdView.view === 'month')) refresh();
  renderAttendance(state.crowd);
}));
document.getElementById('crowd-prev').addEventListener('click', () => {
  crowdView.back += 1;
  if (!state?.plans) refresh();
  renderAttendance(state.crowd);
});
document.getElementById('crowd-next').addEventListener('click', () => { crowdView.back = Math.max(-CROWD_AHEAD[crowdView.view], crowdView.back - 1); renderAttendance(state.crowd); });
document.getElementById('retry').addEventListener('click', () => refresh());
// Bind to Telegram SDK immediately if already loaded, else as soon as the async script finishes.
initTelegram();
document.getElementById('tg-sdk')?.addEventListener('load', initTelegram, { once: true });
if (activeTab() === 'today') {
  // Consume the /api/today request started by the inline boot script in <head>, then hydrate full
  // /api/state after Today has painted so the ~140 KB snapshot never competes with first paint.
  const boot = window.__bootToday || fetch('/api/today', { headers: apiHeaders(), cache: 'no-cache' })
    .then(r => (r.ok ? r.json().then(today => ({ today, checkedAt: r.headers.get('Date') || Date.now() })) : null))
    .catch(() => null);
  boot.then(res => {
    if (res && !freshState) {
      render(res.today, res.checkedAt);
      saveTodayCache(res.today);
      if (pendingSwapRef && res.today.workout?.live?.swap?.ref === pendingSwapRef) {
        pendingSwapRef = null;
        history.replaceState(null, '', `${location.pathname}${location.hash}`);
        openSwapPicker(res.today.workout.live.swap);
      }
    }
    requestAnimationFrame(() => setTimeout(() => { loadExtra(); refresh(); }, 50));
  });
} else {
  loadExtra();
  refresh();
}
// The service worker (web/sw.js) opens the app from cache on reopen. Release builds serve it;
// debug builds answer 404, so edits to web/ still show on refresh.
if ('serviceWorker' in navigator) {
  window.addEventListener('load', () => navigator.serviceWorker.register('/sw.js', { updateViaCache: 'none' }).catch(() => {}));
}
window.addEventListener('focus', () => { active = true; refresh(); });
async function refreshLive() {
  if (sending) return true;
  // If we only have a partial /api/today snapshot (e.g. initial /api/state failed), self-heal to full state.
  if (!state?.plans) return refresh();
  try {
    const response = await fetch('/api/live', { headers: apiHeaders(), cache: 'no-cache' });
    if (response.status === 401) {
      showLoadError(true);
      return false;
    }
    if (!response.ok) throw new Error('Live unavailable');
    const checkedAt = response.headers.get('Date') || Date.now();
    const live = await response.json();
    if (sending || (state?.captured_at && live.captured_at < state.captured_at)) return true;
    // If a workout ended or started, pull full state so History/KPIs catch up too.
    if (Boolean(live.workout) !== Boolean(state?.workout)) return refresh();
    render({ ...state, ...live }, checkedAt);
    failures = 0;
    document.getElementById('load-error').hidden = true;
    return true;
  } catch {
    failures += 1;
    if (failures >= 2 || !state) showLoadError(false);
    return false;
  }
}

// Mid-workout every 3 s via lightweight /api/live; otherwise full /api/state every 10 s.
let lastPoll = Date.now();
setInterval(() => {
  const live = Boolean(state?.workout && activeTab() === 'today');
  if (!active || document.hidden || Date.now() - lastPoll < (live ? 3000 : 10000)) return;
  lastPoll = Date.now();
  if (live) refreshLive();
  else refresh();
}, 1000);
document.addEventListener('visibilitychange', () => !document.hidden && refresh());
