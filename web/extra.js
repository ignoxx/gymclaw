/* Secondary tabs (Progress, History, Exercises, Settings/Memory) and detail/swap sheets.
   Loaded asynchronously after Today paints so initial Mini App load only parses Today's code. */
(() => {
const WEEKDAYS = ['Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat', 'Sun'];
let selectedExercise = null;
const toDisplayBody = kg => kg === null || kg === undefined ? kg : isLb() ? Math.round((kg / KG_PER_LB) * 10) / 10 : kg;
const bodyWeightText = kg => `${Number(toDisplayBody(kg))} ${weightUnit()}`;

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

/* Tiered swap picker sheet: top picks → same primary muscle → broader/related → full catalog search. */
function openSwapPicker(swap, closeAfter = false) {
  const { dialog, sheet } = openSheet('swap-sheet');
  const head = el('div', 'swap-head');
  const title = el('h2', 'title', `Swap ${swap.exercise || 'exercise'}`);
  title.id = 'ex-detail-title';
  head.append(title);
  const meta = [swap.muscle, swap.equipment].filter(Boolean).join(' · ');
  if (meta) head.append(el('p', 'subtitle', meta));
  sheet.append(head);

  const pick = async data => {
    haptic.select();
    dialog.close();
    const shouldClose = closeAfter && Boolean(tg);
    const ok = await coachTap(data);
    if (shouldClose && ok) tgTry(() => tg.close());
  };

  if (swap.later || swap.skip) {
    const quick = el('div', 'live-actions swap-quick');
    if (swap.later) quick.append(btn('chip', 'Do it later', () => pick(swap.later)));
    if (swap.skip) quick.append(btn('chip', 'Skip exercise', () => pick(swap.skip)));
    sheet.append(quick);
  }

  let query = '';
  let equipment = null;
  let showAll = false;

  const search = el('input', 'swap-search');
  search.type = 'search';
  search.placeholder = 'Search any exercise or muscle…';
  search.setAttribute('aria-label', 'Search exercises');
  sheet.append(search);

  const chips = el('div', 'chips swap-chips');
  sheet.append(chips);

  const body = el('div', 'swap-body');
  sheet.append(body);

  const usedIds = new Set(swap.used || []);
  const kind = eq => (EQUIPMENT.includes(eq) ? eq : 'Other');

  function renderChips() {
    chips.replaceChildren(...[null, ...EQUIPMENT, 'Other'].map(value =>
      btn('chip', value || 'All', () => {
        haptic.select();
        equipment = value;
        renderChips();
        renderBody();
      }, { 'aria-pressed': equipment === value })));
  }

  function makeTile(option, showMuscle) {
    const tile = el('button', 'ex-tile');
    tile.type = 'button';
    tile.append(thumb(option.svg_url), el('span', '', option.name));
    const sub = showMuscle
      ? [option.muscle, option.equipment].filter(Boolean).join(' · ')
      : option.equipment || '';
    if (sub) tile.append(el('small', '', sub));
    if (option.source === 'workout') tile.append(el('em', 'tag', 'Back to it'));
    else if (option.source === 'template') tile.append(el('em', 'tag', 'In plan'));
    tile.addEventListener('click', () => pick(option.data));
    return tile;
  }

  function renderTier(heading, note, items, showMuscle) {
    if (!items.length) return;
    const section = el('section', 'swap-tier');
    const titleRow = el('div', 'section-heading');
    titleRow.append(el('h3', '', heading), el('span', '', note));
    const grid = el('div', 'swap-grid');
    for (const item of items) grid.append(makeTile(item, showMuscle));
    section.append(titleRow, grid);
    body.append(section);
  }

  function renderBody() {
    body.replaceChildren();
    const q = query.trim().toLowerCase();
    const matches = item => {
      if (equipment && kind(item.equipment) !== equipment) return false;
      if (!q) return true;
      return [item.name, item.muscle, item.equipment, ...(item.secondary_muscles || [])]
        .some(t => String(t || '').toLowerCase().includes(q));
    };

    const top = (swap.top || []).filter(matches);
    const same = (swap.same || []).filter(matches);
    const related = (swap.related || []).filter(matches);

    renderTier('Top picks', `${top.length}`, top, false);
    renderTier(swap.muscle ? `Same muscle · ${swap.muscle}` : 'Same muscle', `${same.length}`, same, false);
    renderTier('Broader & related', `${related.length}`, related, true);

    const shown = new Set([...(swap.top || []), ...(swap.same || []), ...(swap.related || [])].map(o => o.id));
    if (q || showAll) {
      if (!catalog) {
        loadCatalog().then(() => dialog.open && renderBody());
        body.append(el('p', 'empty', 'Loading catalog…'));
        return;
      }
      const other = catalog
        .filter(i => !usedIds.has(i.guide_id) && !shown.has(i.guide_id))
        .filter(matches)
        .map(i => ({
          id: i.guide_id,
          name: i.name,
          muscle: i.muscle,
          equipment: i.equipment,
          svg_url: i.svg_url,
          data: `gc:sub:${swap.ref}:${i.guide_id}`,
        }));
      renderTier('All other exercises', `${other.length}`, other, true);
    } else {
      body.append(btn('link swap-more', 'Browse all exercises', () => {
        haptic.select();
        showAll = true;
        renderBody();
      }));
    }

    if (!body.querySelector('.ex-tile')) {
      body.append(el('p', 'empty', q ? `Nothing matches “${query.trim()}”.` : 'No matches for this equipment filter.'));
    }
  }

  search.addEventListener('input', () => {
    query = search.value;
    renderBody();
  });

  renderChips();
  renderBody();
  showSheet(dialog, false);
  syncMain();
}


/* ---------- Progress ---------- */

function renderKpis(insights) {
  const k = insights.kpis;
  const change = k.volume_prev_7d ? Math.round((k.volume_7d - k.volume_prev_7d) / k.volume_prev_7d * 100) : null;
  const tiles = [
    ['Workouts', k.workouts_30d, 'last 30 days'],
    ['This week', `${k.this_week}/${insights.target}`, 'sessions done'],
    ['Volume', tonnes(k.volume_7d), change === null ? 'last 7 days' : `last 7 days · ${change >= 0 ? '+' : ''}${change}%`],
    ['Records', k.prs_30d, 'heavier top sets, 30 days'],
  ];
  const box = document.getElementById('kpis');
  box.replaceChildren();
  for (const [label, value, note] of tiles) {
    const tile = el('div', 'kpi');
    tile.append(el('span', '', label), el('strong', '', value), el('small', '', note));
    box.append(tile);
  }
}

function renderWeeks(insights) {
  const box = document.getElementById('weeks-chart');
  document.getElementById('target-label').textContent = `Target ${insights.target}`;
  const weeks = insights.weeks;
  // Even top so the midline is a whole number of sessions.
  const chart = frame(box, Math.ceil((Math.max(insights.target, ...weeks.map(w => w.count)) + 1) / 2) * 2, { label: 'Sessions per week' });
  const slot = (chart.W - chart.L - chart.R) / weeks.length;
  const width = Math.min(34, slot * 0.6);
  weeks.forEach((week, index) => {
    const cx = chart.L + slot * (index + 0.5);
    const top = chart.y(week.count), base = chart.y(0);
    if (week.count) {
      const height = base - top;
      const r = Math.min(4, height);
      chart.svg.append(svgEl('path', { class: `bar${week.count >= insights.target ? ' met' : ''}`,
        d: `M${cx - width / 2},${base} V${top + r} Q${cx - width / 2},${top} ${cx - width / 2 + r},${top} H${cx + width / 2 - r} Q${cx + width / 2},${top} ${cx + width / 2},${top + r} V${base} Z` }));
    }
    if (index % (weeks.length > 6 && chart.W < 420 ? 2 : 1) === 0) chart.svg.append(svgText(cx, chart.H - 6, week.label, { 'text-anchor': 'middle' }));
    const hit = svgEl('rect', { x: cx - slot / 2, y: chart.T, width: slot, height: chart.H - chart.T - chart.B, class: 'hit' });
    hover(hit, event => showTip(event, `Week of ${week.label}`, [[`${week.count} of ${insights.target}`, 'sessions']]));
    chart.svg.append(hit);
  });
  const target = chart.y(insights.target);
  chart.svg.insertBefore(svgEl('line', { x1: chart.L, x2: chart.W - chart.R, y1: target, y2: target, class: 'target-line' }), chart.svg.querySelector('.hit'));
}

function renderProgress(insights) {
  const select = document.getElementById('exercise-select');
  const box = document.getElementById('progress-chart');
  const series = insights.progress;
  if (!series.length) {
    select.hidden = true;
    box.replaceChildren(el('p', 'empty', 'Finish a workout to see progress here.'));
    return;
  }
  select.hidden = false;
  if (!series.some(s => s.id === selectedExercise)) {
    // Default: the exercise with the most sessions.
    selectedExercise = [...series].sort((a, b) => b.points.length - a.points.length)[0].id;
  }
  select.replaceChildren(...series.map(s => { const option = el('option', '', s.name); option.value = s.id; option.selected = s.id === selectedExercise; return option; }));
  drawProgress(box, series.find(s => s.id === selectedExercise).points);
}

/* Best set per session as a line: estimated 1RM, or reps for bodyweight. Progress and an exercise's
   detail both draw it; `box` must be visible, since the chart measures it. */
function drawProgress(box, points) {
  // Bodyweight exercises have no weight to estimate from: plot reps instead.
  const bodyweight = points.every(p => !p.weight);
  const value = p => bodyweight ? p.reps : toDisplay(p.e1rm);
  const values = points.map(value);
  const low = Math.max(0, Math.floor((Math.min(...values) * 0.9) / 5) * 5);
  const top = Math.ceil(Math.max(...values) * 1.05 / 5) * 5 || 5;
  const chart = frame(box, top - low, { label: bodyweight ? 'Best set reps per session' : 'Estimated 1-rep max per session' });
  // Shift labels: the axis starts at `low`, not 0, so small progress stays visible.
  chart.svg.querySelectorAll('text.label').forEach((label, i) => { label.textContent = Math.round(low + [0, (top - low) / 2, top - low][i]); });
  const y = v => chart.y(v - low);
  const xs = points.map((_, i) => points.length === 1 ? (chart.L + chart.W - chart.R) / 2 : chart.L + 12 + i * (chart.W - chart.L - chart.R - 24) / (points.length - 1));
  chart.svg.append(svgEl('path', { class: 'line', d: points.map((p, i) => `${i ? 'L' : 'M'}${xs[i]},${y(value(p))}`).join(' ') }));
  points.forEach((p, i) => chart.svg.append(svgEl('circle', { cx: xs[i], cy: y(value(p)), r: 4, class: 'point' })));
  const every = Math.ceil(points.length / (chart.W < 420 ? 4 : 7));
  points.forEach((p, i) => { if (i % every === 0 || i === points.length - 1) chart.svg.append(svgText(xs[i], chart.H - 6, p.label.replace(/^\w+ /, ''), { 'text-anchor': 'middle' })); });
  crosshair(chart, xs, i => ({ title: points[i].label, y: y(value(points[i])),
    rows: bodyweight ? [[`${points[i].reps} reps`, 'best set']] : [[`≈ ${kgs(points[i].e1rm)}`, '1RM'], [`${points[i].reps} × ${kgs(points[i].weight)}`, 'best set']] }));
}

function renderMuscles(insights) {
  const box = document.getElementById('muscle-chart');
  box.replaceChildren();
  if (!insights.muscles.length) {
    box.append(el('p', 'empty', 'No training in the last 4 weeks.'));
    return;
  }
  // Bodyweight-only weeks have no tonnage: never divide by zero.
  const max = Math.max(1, ...insights.muscles.map(m => m.volume));
  for (const muscle of insights.muscles) {
    const row = el('div', 'bar-row');
    const track = el('div', 'bar-track');
    const fill = el('div', 'bar-fill');
    fill.style.width = `${Math.max(2, muscle.volume / max * 100)}%`;
    track.append(fill);
    row.append(el('span', 'bar-label', muscle.muscle), track, el('span', 'bar-value', tonnes(muscle.volume)));
    hover(row, event => showTip(event, muscle.muscle, [[tonnes(muscle.volume), 'volume'], [muscle.sets, 'working sets']]));
    box.append(row);
  }
}

function renderHeatmap(insights) {
  const box = document.getElementById('heatmap');
  const panel = box.closest('section');
  box.replaceChildren();
  const cells = insights.heatmap;
  const label = document.getElementById('quiet-label');
  if (!cells.length && !state?.crowd?.polling) {
    if (panel) panel.hidden = true;
    return;
  }
  if (panel) panel.hidden = false;
  if (!cells.length) {
    label.textContent = '';
    box.append(el('p', 'empty', 'Collecting check-ins…'));
    return;
  }
  const hours = cells.map(c => c.hour);
  const first = Math.min(...hours), last = Math.max(...hours);
  const max = Math.max(...cells.map(c => c.count));
  const lookup = new Map(cells.map(c => [`${c.weekday}-${c.hour}`, c]));
  // Quietest daytime hour with data (night hours at a 24/7 gym aren't useful advice).
  const daytime = cells.filter(c => c.hour >= 7 && c.hour <= 21);
  const quiet = (daytime.length ? daytime : cells).reduce((a, b) => (b.count < a.count ? b : a));
  label.textContent = `Quietest: ${WEEKDAYS[quiet.weekday]} ${clock(quiet.hour * 60)}`;
  box.style.setProperty('--hours', last - first + 1);
  box.append(el('span'));
  for (let h = first; h <= last; h++) box.append(el('span', 'hm-hour', h % 3 === 0 || h === first ? String(h).padStart(2, '0') : ''));
  WEEKDAYS.forEach((name, day) => {
    box.append(el('span', 'hm-day', name));
    for (let h = first; h <= last; h++) {
      const cell = lookup.get(`${day}-${h}`);
      const node = el('span', `hm-cell${cell ? '' : ' none'}`);
      if (cell) {
        // One hue, light to dark: busier is darker.
        node.style.setProperty('--t', (cell.count / max).toFixed(3));
        hover(node, event => showTip(event, `${name} ${clock(h * 60)}–${clock(h * 60 + 60)}`, [[`~${cell.count}`, 'checked in'], [cell.days, cell.days === 1 ? 'day of data' : 'days of data']]));
      }
      box.append(node);
    }
  });
}

/* Daily weight swings 1–2 kg: raw weigh-ins as faint dots, the 7-day average as the line. Time-scaled x,
   because weigh-ins are irregular (a backfill may be weekly, then daily). */
function renderWeight(insights) {
  const box = document.getElementById('weight-chart');
  const points = insights.weight || [];
  document.getElementById('weight-legend').hidden = !points.length;
  if (!points.length) {
    box.replaceChildren(el('p', 'empty', 'Send gymclaw a photo of your scale to start tracking.'));
    renderWeightLog([]);
    return;
  }
  const values = points.flatMap(p => [toDisplayBody(p.kg), toDisplayBody(p.avg)]);
  const low = Math.floor(Math.min(...values) - 0.5), top = Math.ceil(Math.max(...values) + 0.5);
  const chart = frame(box, top - low, { label: 'Body weight: weigh-ins and 7-day average' });
  chart.svg.querySelectorAll('text.label').forEach((label, i) => { label.textContent = low + [0, (top - low) / 2, top - low][i]; });
  const day = date => Date.parse(date) / 864e5;
  const first = day(points[0].date), span = Math.max(1, day(points.at(-1).date) - first);
  const x = date => chart.L + 12 + (day(date) - first) / span * (chart.W - chart.L - chart.R - 24);
  const y = kg => chart.y(kg - low);
  const ticks = Math.min(span, chart.W < 420 ? 3 : 6);
  for (let i = 0; i <= ticks; i++) {
    const at = new Date((first + span * i / ticks) * 864e5);
    chart.svg.append(svgText(x(at.toISOString().slice(0, 10)), chart.H - 6, `${at.getUTCDate()} ${at.toLocaleDateString('en-US', { month: 'short', timeZone: 'UTC' })}`, { 'text-anchor': 'middle' }));
  }
  points.forEach(p => chart.svg.append(svgEl('circle', { cx: x(p.date), cy: y(toDisplayBody(p.kg)), r: 3, class: 'weigh-in' })));
  chart.svg.append(svgEl('path', { class: 'line', d: points.map((p, i) => `${i ? 'L' : 'M'}${x(p.date).toFixed(1)},${y(toDisplayBody(p.avg)).toFixed(1)}`).join(' ') }));
  crosshair(chart, points.map(p => x(p.date)), i => ({ title: points[i].label,
    rows: [[bodyWeightText(points[i].kg), 'weigh-in', 'weigh-in'], [bodyWeightText(points[i].avg), '7-day average', 'today']], y: y(toDisplayBody(points[i].avg)) }));
  renderWeightLog(points);
}

function renderWeightLog(points) {
  const host = document.getElementById('weight-log');
  if (!host || host.contains(document.activeElement)) return;
  host.replaceChildren();
  const last = points.at(-1)?.kg;
  let value = last !== undefined ? toDisplayBody(last) : null;
  host.append(stepper('Body weight', value, { step: 0.1, min: isLb() ? 45 : 20, base: isLb() ? 165 : 75, unit: weightUnit(), decimal: true, onChange: v => { value = v; } }));
  const save = el('button', 'save', 'Log');
  save.type = 'button';
  save.addEventListener('click', async () => {
    if (!value) { toast('Enter a weight first', true); return; }
    save.disabled = true;
    try {
      await toolCall('body_log', { entries: [{ kg: toKg(value) }] });
      haptic.done();
      toast(`Logged ${value} ${weightUnit()}`);
    } catch (error) {
      haptic.done(false);
      toast(error.message, true);
    } finally { save.disabled = false; }
  });
  host.append(save);
}

function renderInsights(data) {
  renderKpis(data.insights);
  renderWeeks(data.insights);
  renderProgress(data.insights);
  renderMuscles(data.insights);
  renderHeatmap(data.insights);
  renderWeight(data.insights);
}

/* ---------- History ---------- */


function renderHistory(history) {
  const box = document.getElementById('history');
  // Keep expanded workouts expanded when new data re-renders the list.
  const open = new Set([...box.querySelectorAll('details[open]')].map(item => item.dataset.key));
  box.replaceChildren();
  document.getElementById('history-count').textContent = `${history.length} workout${history.length === 1 ? '' : 's'}`;
  if (!history.length) {
    box.append(el('p', 'empty', 'No finished workouts yet.'));
    return;
  }
  for (const workout of history) {
    const item = el('details', 'workout');
    item.dataset.key = `${workout.date} ${workout.time}`;
    item.open = open.has(item.dataset.key);
    const summary = el('summary');
    const when = el('div', 'when');
    when.append(el('strong', '', workout.label), el('span', '', workout.time));
    const what = el('div', 'what');
    // A ride or a plank shows its time, not "0 sets · 0 kg".
    const timed = workout.exercises.flatMap(e => e.sets).reduce((sum, s) => sum + (s.seconds || 0), 0);
    const work = [timed && `${duration(timed)} timed`, workout.sets && `${workout.sets} sets`, workout.volume && tonnes(workout.volume)];
    what.append(el('strong', '', workout.template), el('span', '', [`${workout.minutes} min`, ...work.filter(Boolean)].join(' · ')));
    const tags = el('div', 'tags');
    if (workout.prs.length) tags.append(el('em', 'tag pr', `${workout.prs.length} PR${workout.prs.length > 1 ? 's' : ''}`));
    if (workout.crowd) tags.append(el('em', `tag ${dataClass('crowd', workout.crowd)}`, workout.crowd));
    summary.append(when, what, tags);
    const table = el('div', 'sets');
    for (const exercise of workout.exercises) {
      const row = el('div', 'set-row');
      // The name opens the exercise, as everywhere else in the app.
      const name = el('button', 'set-name', exercise.name);
      name.type = 'button';
      name.addEventListener('click', () => openExercise({ id: exercise.id, name: exercise.name, svg_url: exercise.svg_url }));
      if (workout.prs.includes(exercise.name)) name.append(el('em', 'tag pr', 'PR'));
      const list = el('span', 'set-list');
      for (const s of exercise.sets) {
        const chip = el('button', 'set-chip', s.text || (s.seconds ? duration(s.seconds) : `${s.reps}×${s.weight}`));
        chip.type = 'button';
        chip.title = 'Tap to edit set';
        chip.addEventListener('click', () => openSetEditor(exercise, s));
        list.append(chip);
      }
      row.append(name, list);
      table.append(row);
    }
    item.append(summary, table);
    box.append(item);
  }
}

/* ---------- Memory ---------- */

const PLACEHOLDER = { owner: 'Add something gymclaw should know', learned: 'Add a pattern' };

/* A Memory change that didn't go through: the row is marked, and it's said and felt. */
function failed(node, error) {
  node.classList.add('failed');
  haptic.done(false);
  toast(`Didn't save: ${error.message}`, true);
}

/* One line per note: click to edit in place, Enter saves, Esc cancels. An emptied line reverts. */
function editable(text, placeholder, save) {
  const node = el('span', 'note-text', text);
  node.contentEditable = 'plaintext-only';
  node.spellcheck = true;
  node.enterKeyHint = 'done';
  node.dataset.placeholder = placeholder;
  node.addEventListener('keydown', event => {
    if (event.key === 'Enter') { event.preventDefault(); node.blur(); }
    if (event.key === 'Escape') { node.textContent = text; node.blur(); }
  });
  node.addEventListener('blur', async () => {
    const next = node.textContent.trim();
    if (!next || next === text) { node.textContent = text; return; }
    // A failed save keeps what was typed, so it can be tried again.
    try { await save(next); haptic.done(); } catch (error) { node.closest('li').classList.add('failed'); haptic.done(false); toast(`Not saved: ${error.message}`, true); }
  });
  return node;
}

function renderMemory(memory) {
  // Memory has a character budget per kind; past it the agent condenses before adding.
  for (const usage of document.querySelectorAll('.usage')) {
    const { used, limit } = memory.usage[usage.dataset.kind];
    // Only worth a glance once it's filling up.
    usage.textContent = used >= limit * 0.8 ? ` · ${Math.round(used / limit * 100)}% full` : '';
    usage.classList.toggle('warn', used >= limit * 0.9);
  }
  for (const list of document.querySelectorAll('.notes[data-kind]')) {
    // Don't replace a line while it's being typed in; the next refresh catches up.
    if (list.contains(document.activeElement)) continue;
    const kind = list.dataset.kind;
    list.replaceChildren();
    for (const note of memory[kind]) {
      const item = el('li', 'note');
      const forget = el('button', 'forget', '×');
      forget.setAttribute('aria-label', 'Forget');
      forget.addEventListener('click', () => {
        if (tgHas('6.2')) {
          tg.showConfirm(`Forget “${note.text}”?`, ok => ok && toolCall('note_delete', { id: note.id }).catch(error => failed(item, error)));
          return;
        }
        // Two taps: the first arms it, the second forgets.
        if (!item.classList.contains('armed')) { item.classList.add('armed'); forget.textContent = 'Forget?'; return; }
        forget.blur();
        toolCall('note_delete', { id: note.id }).catch(error => failed(item, error));
      });
      forget.addEventListener('blur', () => { item.classList.remove('armed'); forget.textContent = '×'; });
      const text = editable(note.text, '', next => toolCall('note_edit', { id: note.id, text: next }));
      const stamp = note.expires_at ? `until ${note.expires_at} · ${ago(note.updated_at)}` : ago(note.updated_at);
      item.append(text, el('time', '', stamp), forget);
      list.append(item);
    }
    const add = el('li', 'note add');
    add.append(editable('', PLACEHOLDER[kind], next => toolCall('note_add', { kind, text: next })));
    list.append(add);
  }
}

/* What the agent built: one line each with an on/off switch, its versions (restore any) under it.
   Then the requests it couldn't handle, newest first. Both edit only through extension_edit. */
function renderExtensions(extensions) {
  const list = document.getElementById('extensions');
  list.replaceChildren();
  for (const item of extensions.items) {
    const row = el('li', `note ext${item.enabled ? '' : ' off'}`);
    const details = el('details', 'note-text');
    const summary = el('summary');
    summary.append(el('strong', '', item.name), ` · ${item.kind} · ${item.summary}`);
    details.append(summary);
    for (const v of item.versions) {
      const line = el('div', 'ext-version', `v${v.version} ${v.when} · ${v.author}${v.enabled ? '' : ' · off'} · ${v.summary}`);
      if (!v.same) {
        const restore = el('button', 'forget', 'Restore');
        restore.addEventListener('click', () => toolCall('extension_edit', { id: item.id, restore_version: v.version }).catch(error => failed(row, error)));
        line.append(' ', restore);
      }
      details.append(line);
    }
    const toggle = el('button', 'forget', item.enabled ? 'Turn off' : 'Turn on');
    toggle.addEventListener('click', () => toolCall('extension_edit', { id: item.id, enabled: !item.enabled }).catch(error => failed(row, error)));
    row.append(details, toggle);
    list.append(row);
  }
  if (!extensions.items.length) list.append(el('li', 'note empty', 'Nothing yet.'));
  const gaps = document.getElementById('gaps');
  gaps.replaceChildren();
  for (const gap of extensions.gaps) {
    const row = el('li', 'note');
    row.append(el('span', 'note-text', `${gap.asked} — ${gap.why}${gap.source === 'agent' ? ` (tried: ${gap.tried})` : ''}`), el('time', '', gap.when));
    gaps.append(row);
  }
  gaps.closest('section').hidden = !extensions.gaps.length;
}

/* ---------- Exercises ---------- */

// Head to toe, so lists read like a body map; anything else sorts last.
const MUSCLES = ['Chest', 'Shoulders', 'Rear Delts', 'Triceps', 'Biceps', 'Forearms', 'Back', 'Lats', 'Upper Back', 'Lower Back', 'Core',
  'Glutes', 'Quads', 'Hamstrings', 'Legs', 'Adductors', 'Hips', 'Calves', 'Posterior Chain', 'Mobility'];
// Catalog chips: the common kinds; the rest (wall, towel, chair, …) share "Other".
const EQUIPMENT = ['Machine', 'Cable', 'Dumbbell', 'Barbell', 'Bodyweight', 'Pull-up Bar', 'Resistance Band', 'Cardio'];
const exView = { view: 'plans', query: '', equipment: null };
let catalog = null;
let detailOf = null;

const setText = set => set.text ? set.text : set.seconds ? duration(set.seconds) : set.weight ? `${set.reps} × ${kgs(set.weight)}` : `${set.reps} reps`;
// Heaviest set; more reps break a tie. Timed: the longest.
/* Heaviest set; `rank` is the weight with better up (less help on an assisted machine). */
const rank = s => s.rank ?? s.weight;
const bestSet = sets => sets.reduce((a, b) => (rank(b) > rank(a) || (rank(b) === rank(a) && (b.reps > a.reps || (b.seconds || 0) > (a.seconds || 0))) ? b : a));
// What "best" means for the set: the longest plank, the farthest row, the most reps, the heaviest lift.
const bestNote = set => set.seconds ? 'longest set' : set.meters ? 'farthest set' : !set.weight ? 'most reps' : 'heaviest set';
const muscleRank = muscle => { const i = MUSCLES.indexOf(muscle); return i < 0 ? MUSCLES.length : i; };

/* Every exercise ever logged, from History (newest workout first), with its sessions newest first. */
function loggedExercises() {
  const byId = new Map();
  for (const workout of state?.history || []) for (const exercise of workout.exercises) {
    if (!exercise.sets.length) continue;
    const entry = byId.get(exercise.id) || { id: exercise.id, name: exercise.name, muscle: exercise.muscle, svg_url: exercise.svg_url, sessions: [] };
    entry.sessions.push({ label: workout.label, template: workout.template, sets: exercise.sets, pr: workout.prs.includes(exercise.name) });
    byId.set(exercise.id, entry);
  }
  return byId;
}

/* Items grouped by muscle, head to toe: [[muscle, items], …]. */
function byMuscle(items) {
  const groups = new Map();
  for (const item of items) groups.set(item.muscle || 'Other', [...(groups.get(item.muscle || 'Other') || []), item]);
  return [...groups.entries()].sort((a, b) => muscleRank(a[0]) - muscleRank(b[0]) || a[0].localeCompare(b[0]));
}

function exerciseRow(item, sub, aside, open) {
  const row = el('button', 'ex-row');
  row.type = 'button';
  const text = el('div');
  text.append(el('strong', '', item.name), el('span', '', sub));
  row.append(thumb(item.svg_url), text, el('em', '', aside || ''));
  row.addEventListener('click', open);
  return row;
}

function group(title, note, children) {
  const panel = el('section', 'panel ex-group');
  const heading = el('div', 'section-heading');
  heading.append(el('h2', '', title), el('span', '', note));
  panel.append(heading, ...children);
  return panel;
}

async function loadCatalog() {
  if (catalog) return;
  try {
    const response = await fetch('/api/catalog', { headers: apiHeaders() });
    if (!response.ok) throw new Error('catalog');
    catalog = await response.json();
  } catch { catalog = []; }
}

function renderExercises() {
  document.querySelectorAll('#ex-views button').forEach(button => button.setAttribute('aria-pressed', String(button.dataset.ex === exView.view)));
  const list = document.getElementById('ex-list');
  list.replaceChildren();
  const query = exView.query.trim().toLowerCase();
  const matches = (...texts) => !query || texts.some(text => String(text || '').toLowerCase().includes(query));
  const logged = loggedExercises();
  const chips = document.getElementById('ex-chips');
  chips.hidden = exView.view !== 'catalog';
  if (exView.view === 'plans') {
    for (const plan of state.plans) {
      const exercises = plan.exercises.filter(e => matches(e.name, e.muscle, plan.name));
      if (!exercises.length) continue;
      list.append(group(plan.name, `${exercises.length} exercise${exercises.length === 1 ? '' : 's'}`, exercises.map(e => {
        const last = logged.get(e.id)?.sessions[0];
        const target = e.sets > 1 || (e.measure || 'reps') === 'reps' ? `${e.sets} × ${e.target}` : e.target;
        return exerciseRow(e, target, last ? `Last ${setText(bestSet(last.sets))}` : 'Not logged yet', () => openExercise({ id: e.id }));
      })));
    }
  } else if (exView.view === 'done') {
    const done = [...logged.values()].filter(e => matches(e.name, e.muscle));
    for (const [muscle, items] of byMuscle(done)) {
      list.append(group(muscle, `${items.length}`, items.map(e => {
        const sessions = `${e.sessions.length} session${e.sessions.length === 1 ? '' : 's'} · last ${e.sessions[0].label}`;
        return exerciseRow(e, sessions, setText(bestSet(e.sessions[0].sets)), () => openExercise({ id: e.id }));
      })));
    }
  } else {
    if (!catalog) { loadCatalog().then(() => exView.view === 'catalog' && renderExercises()); list.append(el('p', 'empty', 'Loading…')); return; }
    const kind = equipment => EQUIPMENT.includes(equipment) ? equipment : 'Other';
    chips.replaceChildren(...[null, ...EQUIPMENT, 'Other'].map(value => {
      const chip = el('button', 'chip', value || 'All');
      chip.type = 'button';
      chip.setAttribute('aria-pressed', String(exView.equipment === value));
      chip.addEventListener('click', () => { haptic.select(); exView.equipment = value; renderExercises(); });
      return chip;
    }));
    const yours = new Set(state.plans.flatMap(p => p.exercises.map(e => e.guide_id)));
    const items = catalog.filter(i => matches(i.name, i.muscle, i.equipment) && (!exView.equipment || kind(i.equipment) === exView.equipment));
    for (const [muscle, entries] of byMuscle(items)) {
      const tiles = el('div', 'ex-tiles');
      for (const item of entries) {
        const tile = el('button', `ex-tile${yours.has(item.guide_id) ? ' yours' : ''}`);
        tile.type = 'button';
        tile.append(thumb(item.svg_url), el('span', '', item.name), el('small', '', item.equipment));
        if (yours.has(item.guide_id)) tile.append(el('em', 'tag', 'In a plan'));
        tile.addEventListener('click', () => openExercise({ guide: item }));
        tiles.append(tile);
      }
      list.append(group(muscle, `${entries.length}`, [tiles]));
    }
  }
  if (!list.children.length) list.append(el('p', 'empty', query ? `Nothing matches “${exView.query.trim()}”.` : 'Nothing here yet.'));
}

/* Plan targets of one exercise in one plan. Saves through template_edit_exercise by name: names are
   unique within a plan, while an id can also be another variant's picture. */
function planEditor(plan, exercise) {
  const form = el('form', 'ex-edit');
  form.dataset.plan = plan.id;
  // Mid-workout this edits the plan, not the sets on screen: say so.
  form.append(el('h3', '', `Plan · ${plan.name}${state.workout ? ' · from next session' : ''}`));
  // Names are ExerciseSpec fields, sent as they are.
  // Empty rest means the profile's default for the exercise's role; it shows blank until changed.
  // What the plan can set depends on how the exercise is done: a timed or distance one has no reps or
  // weight here; weight shows when it's lifted, added (dip belt) or assisted.
  const reps = (exercise.measure || 'reps') === 'reps';
  const fields = [['working_sets', 'Sets', exercise.sets, 1, '']];
  if (reps) fields.push(['rep_min', 'Reps from', exercise.rep_min, 1, 'reps'], ['rep_max', 'Reps to', exercise.rep_max, 1, 'reps']);
  fields.push(['rest_seconds', 'Rest', exercise.rest_seconds, 15, 's']);
  const load = exercise.load || 'external';
  if (reps && (!exercise.bodyweight || load !== 'external')) {
    fields.unshift(['target_weight', load === 'added' ? 'Added' : 'Weight', toDisplay(exercise.weight), weightStep(exercise.equipment, exercise.weight), load === 'assisted' ? `${weightUnit()} assist` : weightUnit()]);
  }
  const was = Object.fromEntries(fields.map(([name, , value]) => [name, value ?? null]));
  const values = { ...was };
  const grid = el('div', 'ex-fields');
  for (const [name, label, value, step, unit] of fields) {
    grid.append(stepper(label, value, { step, unit, min: name === 'target_weight' ? 0 : name === 'rest_seconds' ? 15 : 1, nullable: name === 'rest_seconds', decimal: name === 'target_weight',
      onChange: v => { values[name] = v; markDirty(form, `Save ${plan.name}`); } }));
  }
  const save = el('button', 'save', 'Save');
  save.type = 'submit';
  const message = el('span', 'ex-message');
  const actions = el('div', 'ex-actions');
  actions.append(save, message);
  form.append(grid, actions);
  form.addEventListener('submit', async event => {
    event.preventDefault();
    const changes = Object.fromEntries(Object.entries(values).filter(([name, value]) => value !== was[name] && (value !== null || name === 'rest_seconds')).map(([name, value]) => [name, name === 'target_weight' ? toKg(value) : value]));
    if (!Object.keys(changes).length) { message.textContent = 'Nothing changed'; clearDirty(); return; }
    save.disabled = true;
    message.textContent = 'Saving…';
    tg?.MainButton.showProgress();
    try {
      const reloaded = await toolCall('template_edit_exercise', { template_id: plan.id, exercise: exercise.name, changes });
      clearDirty();
      haptic.done();
      if (!reloaded) {
        message.textContent = 'Saved · reload to see it';
        return;
      }
      openExercise(detailOf);
      const saved = document.querySelector(`.ex-edit[data-plan="${CSS.escape(plan.id)}"] .ex-message`);
      if (saved) saved.textContent = 'Saved';
    } catch (error) {
      message.textContent = error.message;
      save.disabled = false;
      tg?.MainButton.hideProgress();
      haptic.done(false);
    }
  });
  return form;
}

/* Your exercises drawn with a catalog entry's picture: plan exercises, then ones only in your history.
   History rows know their picture, not their guide_id, so the picture URL is the link. */
function exercisesWithPicture(guide) {
  const yours = (state?.plans || []).flatMap(plan => plan.exercises.filter(e => e.guide_id === guide.guide_id).map(e => ({ e, where: plan.name })));
  for (const e of loggedExercises().values()) {
    if (e.svg_url === guide.svg_url && !yours.some(y => y.e.id === e.id)) yours.push({ e, where: 'Not in a plan' });
  }
  return yours;
}

/* Detail of an exercise you train or logged ({id}), or of a catalog entry ({guide}). */
function openExercise(of) {
  if (of.guide) {
    const yours = exercisesWithPicture(of.guide);
    // One exercise of yours uses this picture: its detail says more than the catalog entry.
    if (yours.length === 1) return openExercise({ id: yours[0].e.id });
  }
  detailOf = of;
  // The sheet holds the content, so a tap on the dialog itself is a tap on the backdrop.
  const { dialog, sheet } = openSheet();
  const occurrences = of.id ? (state?.plans || []).flatMap(plan => plan.exercises.filter(e => e.id === of.id).map(exercise => ({ plan, exercise }))) : [];
  const logged = of.id ? loggedExercises().get(of.id) : null;
  // An exercise swapped in mid-workout may be in no plan and have no history yet: its queue tile names it.
  const item = of.guide || occurrences[0]?.exercise || logged || (of.name && { name: of.name, svg_url: of.svg_url });
  if (!item) return;
  const head = el('div', 'ex-head');
  const pose = el('div', 'ex-pose');
  pose.append(thumb(item.svg_url));
  const titles = el('div');
  titles.append(el('h2', 'title', item.name), el('p', 'subtitle', [item.muscle, item.equipment || of.guide?.equipment].filter(Boolean).join(' · ')));
  titles.querySelector('h2').id = 'ex-detail-title';
  head.append(pose, titles);
  sheet.append(head);
  if (of.now) {
    // Mid-workout, still to do: switch to it right away (the chat's card follows).
    // Its own button, also in Telegram: the sheet's main button is for saving plan edits.
    sheet.append(btn('save log-button in-sheet', `Do ${item.name} now`, () => { dialog.close(); coachTap(of.now); }));
    // Switching ends a half-done exercise where it is (its sets stay logged): say so before the tap.
    const current = state.workout?.exercises.find(e => e.id === state.workout.active?.id);
    if (current && current.done > 0 && current.done < current.sets) sheet.append(el('p', 'subtitle', `${current.name} ends at ${current.done} of ${current.sets} sets.`));
  }
  if (of.guide) {
    const yours = exercisesWithPicture(of.guide);
    if (yours.length) {
      sheet.append(el('h3', '', 'Yours with this picture'));
      for (const { e, where } of yours) sheet.append(exerciseRow(e, where, '', () => openExercise({ id: e.id })));
    } else sheet.append(el('p', 'empty', 'You haven\'t done this one yet.'));
  }
  if (!of.guide && !logged && !occurrences.length) sheet.append(el('p', 'empty', 'No history for this exercise yet.'));
  if (logged) {
    const all = logged.sessions.flatMap(s => s.sets);
    const stats = el('div', 'ex-stats');
    for (const [label, value, note] of [['Latest', setText(bestSet(logged.sessions[0].sets)), logged.sessions[0].label],
      ['Best', setText(bestSet(all)), bestNote(bestSet(all))], ['Sessions', logged.sessions.length, `${all.length} sets`]]) {
      const stat = el('div', 'kpi');
      // "10 × 86.5 kg": the unit goes small so the number fits on one line.
      const units = / (kg assist|lb assist|kg|lb|reps|min|km|m|s)$/;
      const strong = el('strong', '', String(value).replace(units, ''));
      const unit = String(value).match(units);
      if (unit) strong.append(el('small', '', unit[1]));
      stat.append(el('span', '', label), strong, el('small', '', note));
      stats.append(stat);
    }
    sheet.append(stats);
  }
  for (const { plan, exercise } of occurrences) sheet.append(planEditor(plan, exercise));
  const points = of.id ? (state?.insights?.progress || []).find(s => s.id === of.id)?.points || [] : [];
  const chart = el('div', 'chart');
  if (points.length > 1) sheet.append(el('h3', '', points.every(p => !p.weight) ? 'Best set reps' : 'Estimated 1RM'), chart);
  if (logged) {
    sheet.append(el('h3', '', 'History'));
    const sessions = el('div', 'ex-history');
    for (const session of logged.sessions) {
      const row = el('div', 'ex-session');
      const when = el('span', 'when-cell', session.label);
      if (session.pr) when.append(el('em', 'tag pr', 'PR'));
      row.append(when, el('span', 'set-list', session.sets.map(setText).join('   ')));
      sessions.append(row);
    }
    sheet.append(sessions);
  }
  // The sheet has its own main action (saving a plan edit): the live set's "Log" isn't armed underneath.
  showSheet(dialog);
  if (points.length > 1) drawProgress(chart, points);
}

/* Edit any logged set's numbers (never delete/retype) via set_edit. */
function openSetEditor(exercise, set) {
  const { dialog, sheet } = openSheet();
  const title = el('h2', 'title', `Edit ${exercise.name}`);
  title.id = 'ex-detail-title';
  sheet.append(title, el('p', 'subtitle', `Currently ${set.text}`));
  const form = el('form', 'ex-edit');
  const grid = el('div', 'ex-fields');
  const draft = { weight: toDisplay(set.weight), reps: set.reps, seconds: set.seconds, meters: set.meters };
  if (set.seconds) {
    const long = set.seconds >= 120;
    grid.append(stepper(long ? 'Time' : 'Seconds', long ? set.seconds / 60 : set.seconds,
      { step: long ? 1 : 5, min: long ? 1 : 5, unit: long ? 'min' : 's', decimal: long,
        onChange: v => { draft.seconds = v === null ? null : Math.round(long ? v * 60 : v); markDirty(form, 'Save set'); } }));
  } else if (set.meters) {
    const km = set.meters >= 1000;
    grid.append(stepper('Distance', km ? set.meters / 1000 : set.meters,
      { step: km ? 0.1 : 50, min: km ? 0.1 : 50, unit: km ? 'km' : 'm', decimal: km,
        onChange: v => { draft.meters = v === null ? null : Math.round(km ? v * 1000 : v); markDirty(form, 'Save set'); } }));
  } else {
    if (set.weight || exercise.added) {
      grid.append(stepper(exercise.added ? 'Added' : 'Weight', draft.weight,
        { step: weightStep(exercise.equipment, set.weight), min: 0, unit: exercise.unit || weightUnit(), decimal: true,
          onChange: v => { draft.weight = v; markDirty(form, 'Save set'); } }));
    }
    grid.append(stepper(exercise.per_side ? 'Reps / side' : 'Reps', draft.reps,
      { step: 1, min: 1, unit: 'reps', onChange: v => { draft.reps = v; markDirty(form, 'Save set'); } }));
  }
  const save = el('button', 'save log-button', 'Save set');
  save.type = 'submit';
  const actions = el('div', 'ex-actions');
  actions.append(save);
  form.append(grid, actions);
  form.addEventListener('submit', async event => {
    event.preventDefault();
    const payload = { set_id: set.id };
    if (set.seconds) {
      if (!draft.seconds) { toast('Enter a valid time', true); return; }
      payload.minutes = draft.seconds / 60;
    } else if (set.meters) {
      if (!draft.meters) { toast('Enter a valid distance', true); return; }
      payload.meters = draft.meters;
    } else {
      if (!draft.reps || ((set.weight || exercise.added) && draft.weight === null)) {
        toast('Enter valid numbers first', true);
        return;
      }
      payload.weight = toKg(draft.weight || 0);
      payload.reps = draft.reps;
    }
    save.disabled = true;
    const ok = await runTool('set_edit', payload, 'Set updated', () => { clearDirty(); dialog.close(); });
    if (!ok) save.disabled = false;
  });
  sheet.append(form);
  showSheet(dialog);
}

/* Edit profile timezone in a sheet with device-zone shortcut and IANA autocomplete. */
function openTimezoneEditor(current, browserTz) {
  const { dialog, sheet } = openSheet();
  const title = el('h2', 'title', 'Timezone');
  title.id = 'ex-detail-title';
  sheet.append(title, el('p', 'subtitle', `Currently ${current}`));

  const form = el('form', 'ex-edit');
  const input = document.createElement('input');
  input.type = 'text';
  input.className = 'tz-input';
  input.value = current;
  input.placeholder = 'e.g. America/New_York';
  input.autocomplete = 'off';
  input.autocapitalize = 'none';
  input.spellcheck = false;
  if (typeof Intl.supportedValuesOf === 'function') {
    const listId = 'tz-options';
    const list = document.createElement('datalist');
    list.id = listId;
    for (const tz of Intl.supportedValuesOf('timeZone')) {
      const opt = document.createElement('option');
      opt.value = tz;
      list.append(opt);
    }
    input.setAttribute('list', listId);
    form.append(list);
  }
  form.append(input);

  const actions = el('div', 'ex-actions');
  if (browserTz && browserTz !== current) actions.append(btn('chip sm', `Use ${browserTz}`, () => { input.value = browserTz; }));
  const save = el('button', 'save log-button in-sheet', 'Save timezone');
  save.type = 'submit';
  actions.append(save);
  form.append(actions);

  form.addEventListener('submit', async event => {
    event.preventDefault();
    const tz = input.value.trim();
    if (!tz) { toast('Enter an IANA timezone', true); return; }
    save.disabled = true;
    const ok = await runTool('profile_update', { changes: { timezone: tz } }, `Timezone set to ${tz}`, () => dialog.close());
    if (!ok) save.disabled = false;
  });
  sheet.append(form);
  showSheet(dialog);
}

/* Settings panel on the rebranded Settings + Memory tab. */
let restSaveTimer = null;
let restSaving = false;
function renderSettings(data) {
  const host = document.getElementById('settings');
  if (!host || !data.profile || restSaveTimer || restSaving) return;
  host.replaceChildren();
  const on = Boolean(data.runtime?.enabled);
  const rows = el('div', 'settings-rows');

  const row = (title, sub, control) => {
    const r = el('div', 'setting-row');
    const meta = el('div', 'setting-meta');
    meta.append(el('span', 'setting-label', title));
    if (sub) meta.append(el('small', '', sub));
    const ctrl = el('div', 'setting-control');
    ctrl.append(control);
    r.append(meta, ctrl);
    return r;
  };

  // 1. Weight unit
  const unitSeg = el('div', 'segmented');
  for (const u of ['kg', 'lb']) {
    unitSeg.append(btn('', u, () => {
      if (data.profile.weight_unit === u) return;
      haptic.select();
      runTool('profile_update', { changes: { weight_unit: u } }, `Weights set to ${u}`);
    }, { 'aria-pressed': data.profile.weight_unit === u }));
  }
  rows.append(row('Weight unit', null, unitSeg));

  // 2. Default rest (compact inline stepper with hold-to-repeat and poll-safe auto-save)
  let restVal = data.profile.rest_seconds;
  const restCtrl = el('div', 'mini-stepper');
  const valNode = el('span', '', `${restVal}s`);
  const stepBtn = (label, delta, aria) => {
    const b = btn('', label, null, { 'aria-label': aria });
    const stop = holdToRepeat(b, () => {
      const next = Math.max(15, Math.min(600, restVal + delta));
      if (next === restVal) { stop(); return; }
      haptic.select();
      restVal = next;
      valNode.textContent = `${restVal}s`;
      minus.disabled = restVal <= 15;
      plus.disabled = restVal >= 600;
      clearTimeout(restSaveTimer);
      restSaveTimer = setTimeout(async () => {
        restSaveTimer = null;
        restSaving = true;
        await runTool('profile_update', { changes: { rest_seconds: restVal } }, `Default rest ${restVal}s`);
        restSaving = false;
      }, 450);
    }, 420, 120);
    return b;
  };
  const minus = stepBtn('−', -15, 'Less rest');
  const plus = stepBtn('+', 15, 'More rest');
  minus.disabled = restVal <= 15;
  plus.disabled = restVal >= 600;
  restCtrl.append(minus, valNode, plus);
  rows.append(row('Default rest', 'Between working sets', restCtrl));

  // 3. Reminders & weekly plan (On | Paused segmented control)
  const remSeg = el('div', 'segmented');
  for (const [label, want] of [['On', true], ['Paused', false]]) {
    remSeg.append(btn('', label, () => {
      if (on === want) return;
      haptic.select();
      runTool(want ? 'runtime_resume' : 'runtime_pause', want ? { owner_asked: true } : {}, want ? 'Reminders on' : 'Reminders paused');
    }, { 'aria-pressed': on === want }));
  }
  rows.append(row('Reminders & plan', `${data.profile.weekly_target_sessions}/wk · ${data.profile.earliest_workout_start}–${data.profile.latest_workout_finish}`, remSeg));

  // 4. Timezone (show current IANA zone; 1-tap device sync when different, or edit in sheet)
  const browserTz = (() => { try { return Intl.DateTimeFormat().resolvedOptions().timeZone || ''; } catch { return ''; } })();
  const tzCtrl = document.createDocumentFragment();
  if (browserTz && browserTz !== data.profile.timezone) {
    tzCtrl.append(btn('chip sm', 'Use device', () => {
      haptic.select();
      runTool('profile_update', { changes: { timezone: browserTz } }, `Timezone set to ${browserTz}`);
    }));
  }
  tzCtrl.append(btn('chip sm', 'Change', () => openTimezoneEditor(data.profile.timezone, browserTz)));
  rows.append(row('Timezone', data.profile.timezone, tzCtrl));

  // 5. Calendar ICS subscription URL
  if (data.ics_path) {
    const copy = btn('chip sm', 'Copy', async () => {
      const url = new URL(data.ics_path, location.href).href;
      try {
        await navigator.clipboard.writeText(url);
        haptic.done();
        copy.textContent = 'Copied ✓';
        setTimeout(() => { copy.textContent = 'Copy'; }, 1800);
        toast('Calendar link copied');
      } catch { window.prompt('Calendar subscription URL:', url); }
    });
    rows.append(row('Calendar feed', 'Read-only · Apple & Google', copy));
  }
  host.append(rows);
}


document.getElementById('exercise-select').addEventListener('change', event => { selectedExercise = event.target.value; renderProgress(state.insights); });
document.querySelectorAll('#ex-views button').forEach(button => button.addEventListener('click', () => { haptic.select(); exView.view = button.dataset.ex; renderExercises(); }));
document.getElementById('ex-search').addEventListener('input', event => { exView.query = event.target.value; renderExercises(); });
window.__extra = { openSwapPicker, openExercise, renderInsights, renderHistory, renderExercises, renderSettings, renderMemory, renderExtensions };
})();
