// Marks panel in the Logger tab: attrs on the running session or on today
// (tyres=wet, car_weight=290), and events (a stretch of time with a name).
// The logger stores them as ett annotations; `ett pull --logger` copies them
// into the ett store, where `ett mark` would have put them. Several people can
// mark at once: records are never edited, the latest one wins.

import { logger, annotations, annotate } from '../logger.js';
import * as store from '../store.js';
import { h, fill, toast, ask } from '../ui.js';

let sec, data = null, loading = null, again = false;
let author = '', scope = 'session', history = {}, running = null;

export function init(section) {
  sec = section;
  Promise.all([store.setting('author', ''), store.setting('markHistory', {}), store.setting('markEvent', null)]).then(([a, hi, ev]) => {
    author = a;
    history = hi ?? {};
    running = ev;
    render();
  });
  logger.addEventListener('marks', () => load());
  logger.addEventListener('state', () => {
    if (logger.state === 'connected') load();
    else { data = null; render(); }
  });
}

/** Re-read the marks (one read at a time: BLE reads come in pages). */
export async function load() {
  if (logger.state !== 'connected') return;
  if (loading) { again = true; return loading; }
  loading = (async () => {
    try {
      data = await annotations();
    } catch (e) {
      data = { failed: e.message };
    }
    render();
  })();
  await loading;
  loading = null;
  if (again) { again = false; load(); }
}

const show = v => (typeof v === 'string' ? v : JSON.stringify(v));
const hm = iso => (iso ? new Date(iso).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' }) : '');

async function send(mark, ok) {
  try {
    const r = await annotate({ author, ...mark });
    toast(r.duplicate ? 'Already stored' : ok);
    if (logger.kind === 'wifi') load();  // over Bluetooth the status's marks counter triggers it
  } catch (e) { toast(e.message, 6000); }
}

function remember(key, value) {
  const list = [value, ...(history[key] ?? []).filter(v => v !== value)].slice(0, 8);
  history = { ...history, [key]: list };
  store.setSetting('markHistory', history);
}

function setAttr(key, text) {
  text = text.trim();
  if (!text) return;
  remember(key, text);
  send({ op: 'set', on: scope, attrs: { [key]: text } }, `${key} = ${text} on ${scope === 'session' ? 'the session' : 'today'}`);
}

function render() {
  if (!sec) return;
  sec.hidden = logger.state !== 'connected';
  if (sec.hidden) return;
  const title = h('h2', {}, h('span', {}, 'Marks'), h('button', { value: 'secondary', onclick: () => load() }, 'Refresh'));
  if (!data) return fill(sec, title, h('p', {}, h('small', {}, 'Loading…')));
  if (data.failed) return fill(sec, title, h('p', {}, 'Could not read the marks: ' + data.failed));
  if (!data.available) return fill(sec, title, h('p', {}, h('mark', { 'data-state': 'warn' }, 'unavailable'), ' ', data.error ?? 'The logger has no marks storage.'));

  if (!author) {
    const name = h('input', { type: 'text', placeholder: 'Your name', maxlength: 64, autocomplete: 'name', required: true });
    return fill(sec, title,
      h('p', {}, 'Your name goes on every mark you make, as in ett. It is asked once, on this device.'),
      h('form', { onsubmit: e => { e.preventDefault(); author = name.value.trim(); if (author) store.setSetting('author', author).then(render); } },
        name, h('button', {}, 'Save')));
  }

  const ses = data.session, day = data.dayAttrs;
  const target = scope === 'session' ? ses : day;
  const current = target?.attrs ?? {};
  const scopes = h('fieldset', {}, h('legend', {}, 'Mark on'),
    [['session', `this session${logger.status?.session?.id != null ? ' #' + logger.status.session.id : ''}`], ['day', `today (${data.day ?? '–'}, UTC)`]].map(([v, label]) =>
      h('label', {}, h('input', { type: 'radio', name: 'markscope', checked: scope === v, onchange: () => { scope = v; render(); } }), label)));

  // presets: one row each, the current value as placeholder, recent values to pick
  const rows = data.presets.map(key => {
    const list = h('datalist', { id: `mk-${key}` }, (history[key] ?? []).map(v => h('option', { value: v })));
    const input = h('input', { type: 'text', list: `mk-${key}`, placeholder: key in current ? show(current[key]) : 'value', autocomplete: 'off', size: 14 });
    return h('form', { onsubmit: e => { e.preventDefault(); setAttr(key, input.value); input.value = ''; } },
      h('label', {}, h('b', {}, key), ' '), input, list, h('button', {}, 'Set'));
  });
  const free = h('input', { type: 'text', placeholder: 'key=value (e.g. driver=Anna)', autocomplete: 'off', size: 24 });
  rows.push(h('form', { onsubmit: e => {
    e.preventDefault();
    const m = /^\s*([A-Za-z][\w.]*)\s*=\s*(.+)$/.exec(free.value);
    if (!m) return toast('Write key=value: a letter, then letters, digits, _ or .', 4000);
    setAttr(m[1], m[2]);
    free.value = '';
  } }, free, h('button', { value: 'secondary' }, 'Set')));

  const chips = (t, label, on) => h('p', { 'data-chips': '' }, h('small', {}, label + ':'),
    Object.keys(t?.attrs ?? {}).length
      ? Object.entries(t.attrs).map(([k, v]) => h('mark', {}, `${k}=${show(v)}`,
          h('button', { 'aria-label': `Clear ${k}`, title: 'Clear', onclick: async () => {
            if (await ask(`Clear ${k} on ${on === 'session' ? 'the session' : 'today'}?`, 'Clear')) send({ op: 'unset', on, keys: [k] }, `${k} cleared`);
          } }, '×')))
      : h('small', {}, 'nothing yet'));

  fill(sec, title,
    !data.clockSet && h('p', {}, h('mark', { 'data-state': 'warn' }, 'clock'), ' The logger\'s clock is not set: reconnect to set it, marks need it.'),
    scopes, rows,
    ses ? chips(ses, 'Session', 'session') : h('p', {}, h('small', {}, 'No session values (the clock is not set).')),
    chips(day, 'Today', 'day'),
    events(),
    data.recent.length > 0 && h('details', {}, h('summary', {}, 'Latest marks'),
      h('ul', {}, data.recent.map(r => h('li', {}, h('small', {}, `${hm(r.created)} ${r.author}: ${r.op}${r.on ? ' on ' + r.on : ''} ${r.text}`))))),
    h('p', {}, h('small', {}, `Marking as ${author} (`, h('a', { href: '#logger', onclick: e => { e.preventDefault(); author = ''; render(); } }, 'change'),
      '). Stored on the logger as ett annotations: ', h('code', {}, 'ett pull --logger'), ' copies them.')));
}

/** Events: start now, stop later (kept on this device until stopped), or remove. */
function events() {
  const name = h('input', { type: 'text', placeholder: 'event name (e.g. endurance)', autocomplete: 'off', size: 18, required: true });
  const start = e => {
    e.preventDefault();
    const n = name.value.trim();
    // ett names: letters, digits, _ . - and not digits only (event:3 is the third)
    if (!/^[\p{L}\p{N}_.-]+$/u.test(n) || /^\d+$/.test(n)) return toast('Event names: letters, digits, _ . - (not digits only)', 4000);
    running = { name: n, t0: Date.now() };
    store.setSetting('markEvent', running);
    render();
  };
  const stop = async () => {
    const ev = running;
    try {
      await annotate({ author, op: 'add', kind: 'event', name: ev.name, t0_ms: ev.t0, t1_ms: Date.now() });
      toast(`event:${ev.name} stored`);
      running = null;
      store.setSetting('markEvent', null);
      if (logger.kind === 'wifi') load();
      render();
    } catch (err) { toast(err.message, 6000); }
  };
  return h('div', {},
    running
      ? h('p', {}, h('mark', { 'data-state': 'ok' }, 'running'), ` event:${running.name} since ${new Date(running.t0).toLocaleTimeString()} `,
          h('button', { onclick: stop }, 'Stop and save'), ' ',
          h('button', { value: 'secondary', onclick: async () => { if (await ask('Forget this event without saving it?', 'Forget')) { running = null; store.setSetting('markEvent', null); render(); } } }, 'Forget'))
      : h('form', { onsubmit: start }, name, h('button', { value: 'secondary' }, 'Start event')),
    data.events.length > 0 && h('p', { 'data-chips': '' }, h('small', {}, 'Events:'), data.events.map(ev => h('mark', { title: `by ${ev.author}` },
      `${ev.kind}:${ev.name} ${hm(ev.t0)}–${hm(ev.t1)}`,
      h('button', { 'aria-label': 'Remove', title: 'Remove', onclick: async () => {
        if (await ask(`Remove ${ev.kind}:${ev.name}? (a new record; nothing is deleted)`, 'Remove')) send({ op: 'rm', ref: ev.id }, 'Event removed');
      } }, '×')))));
}
