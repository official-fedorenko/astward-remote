// Панель Astward Remote. Без сборки и зависимостей; xterm.js подгружается только для терминала.
// Всё, что пришло от машин и модулей, попадает на страницу только текстовыми узлами.

const API = '/api/v1';
const FINAL = new Set(['ok', 'error', 'cancelled', 'timeout', 'lost', 'expired', 'denied']);
const CHUNK = 2 * 1024 * 1024;
const HASH_LIMIT = 64 * 1024 * 1024;
const HOUR = 3600;

// ---------- Мелочи ----------

/** Собирает элемент. Имена тегов и атрибутов только из этого файла, чужое только в детях. */
function h(tag, props, ...kids) {
  const el = document.createElement(tag);
  for (const [k, v] of Object.entries(props || {})) {
    if (v == null || v === false) continue;
    if (k.startsWith('on')) el.addEventListener(k.slice(2), v);
    else if (k === 'value' || k === 'checked' || k === 'disabled') el[k] = v;
    else el.setAttribute(k, v === true ? '' : String(v));
  }
  add(el, kids);
  if (props && props.value != null) el.value = props.value;
  return el;
}

function add(el, kids) {
  for (const kid of [kids].flat(Infinity)) {
    if (kid == null || kid === false) continue;
    el.append(kid instanceof Node ? kid : document.createTextNode(String(kid)));
  }
}

function fill(el, ...kids) {
  el.replaceChildren();
  add(el, kids);
  return el;
}

/** Невидимые символы и смена направления текста могут подделать имя или команду: показываем их кодом. */
function clean(s) {
  return String(s ?? '').replace(
    /[\u0000-\u0008\u000b-\u001f\u007f-\u009f\u00ad\u061c\u180e\u200b-\u200f\u2028-\u202e\u2060-\u206f\ufeff\ufff9-\ufffb]/g,
    (c) => `[U+${c.charCodeAt(0).toString(16).toUpperCase().padStart(4, '0')}]`,
  );
}

const bdi = (s, cls) => h('bdi', { class: cls }, clean(s));
const isObj = (v) => v !== null && typeof v === 'object' && !Array.isArray(v);
const arr = (v) => (Array.isArray(v) ? v : []);
const nowS = () => Date.now() / 1000;

/** Управляющие последовательности терминала в обычном выводе не нужны. */
function stripAnsi(s) {
  return s
    .replace(/\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)/g, '')
    .replace(/\x1b[PX^_][^\x1b]*\x1b\\/g, '')
    .replace(/\x1b\[[0-?]*[ -/]*[@-~]/g, '')
    .replace(/\x1b[ -/]*[0-~]/g, '');
}

/**
 * Как это увидел бы терминал: после \r строка пишется заново, \b стирает знак. Строго за один проход:
 * строка вывода бывает длиной в мегабайт, и регулярное выражение с возвратами вешает вкладку.
 */
function settleLines(text) {
  return stripAnsi(text).split('\n').map((line) => {
    let end = line.length;
    while (end > 0 && line[end - 1] === '\r') end--;
    line = line.slice(line.lastIndexOf('\r', end - 1) + 1, end);
    if (!line.includes('\b')) return line;
    const out = [];
    for (const c of line) if (c === '\b') out.pop(); else out.push(c);
    return out.join('');
  }).join('\n');
}

/** Двоичный мусор в выводе: по одному значку на байт, иначе текст распухает в восемь раз. */
const printable = (text) => clean(settleLines(text).replace(/[\x00-\x08\x0b-\x1f\x7f]/g, (c) => (c === '\x07' ? '' : c === '\x7f' ? '\u2421' : String.fromCharCode(0x2400 + c.charCodeAt(0)))));

const plural = new Intl.PluralRules('ru');
function count(n, one, few, many) {
  return `${n} ${{ one, few }[plural.select(n)] ?? many}`;
}

function bytes(n) {
  if (!Number.isFinite(n)) return '';
  const units = ['Б', 'КБ', 'МБ', 'ГБ', 'ТБ'];
  let i = 0;
  while (n >= 1024 && i < 4) { n /= 1024; i++; }
  return `${n.toLocaleString('ru', { maximumFractionDigits: i && n < 100 ? 1 : 0 })} ${units[i]}`;
}

const fmtTime = new Intl.DateTimeFormat('ru', { hour: '2-digit', minute: '2-digit' });
const fmtDay = new Intl.DateTimeFormat('ru', { day: 'numeric', month: 'short', hour: '2-digit', minute: '2-digit' });
const fmtFull = new Intl.DateTimeFormat('ru', { dateStyle: 'medium', timeStyle: 'medium' });

function when(s) {
  if (!Number.isFinite(s) || s <= 0 || s > 1e11) return '';
  const d = new Date(s * 1000);
  const today = d.toDateString() === new Date().toDateString();
  return (today ? fmtTime : fmtDay).format(d);
}

function ago(s) {
  const d = Math.max(0, nowS() - s);
  if (d < 60) return 'только что';
  if (d < HOUR) return `${Math.floor(d / 60)} мин назад`;
  if (d < 86400) return `${Math.floor(d / HOUR)} ч назад`;
  return when(s);
}

function timeEl(s, text = when(s)) {
  if (!text) return null;
  return h('time', { datetime: new Date(s * 1000).toISOString(), title: fmtFull.format(new Date(s * 1000)) }, text);
}

function span(s) {
  s = Math.max(0, Math.round(s));
  if (s < 60) return `${s} с`;
  if (s < HOUR) return `${Math.floor(s / 60)} мин ${s % 60} с`;
  if (s < 86400) return `${Math.floor(s / HOUR)} ч ${Math.floor((s % HOUR) / 60)} мин`;
  return `${Math.floor(s / 86400)} дн ${Math.floor((s % 86400) / HOUR)} ч`;
}

function store(kind, key, value) {
  try {
    if (value === undefined) return JSON.parse(window[kind].getItem(key));
    if (value === null) window[kind].removeItem(key);
    else window[kind].setItem(key, JSON.stringify(value));
  } catch { /* хранилище закрыто или полно */ }
  return null;
}

function sleep(ms, signal) {
  return new Promise((ok, no) => {
    if (signal?.aborted) return no(signal.reason);
    const stop = () => { clearTimeout(t); no(signal.reason); };
    const t = setTimeout(() => { signal?.removeEventListener('abort', stop); ok(); }, ms);
    signal?.addEventListener('abort', stop, { once: true });
  });
}

async function copy(text) {
  try {
    await navigator.clipboard.writeText(text);
  } catch {
    // Без https буфер обмена закрыт, остаётся старый способ.
    const t = h('textarea', { class: 'sr', readonly: true, value: text });
    (document.querySelector('dialog[open]:last-of-type') || document.body).append(t);
    t.select();
    const ok = document.execCommand('copy');
    t.remove();
    if (!ok) return toast('Не удалось скопировать. Выделите текст и скопируйте вручную.', true);
  }
  toast('Скопировано');
}

// ---------- События внутри страницы ----------

const bus = new EventTarget();
const emit = (kind, detail) => bus.dispatchEvent(new CustomEvent(kind, { detail }));
function on(kind, fn, signal) {
  bus.addEventListener(kind, (e) => fn(e.detail), { signal });
}

// ---------- API ----------

const CODES = {
  request_id_reused: 'Запрос с этим номером уже был. Отправьте его ещё раз.',
  unknown_module: 'На машине нет такого модуля.',
  unknown_action: 'Модуль не знает такого действия.',
  bad_args: 'Модуль не принял параметры.',
  denied_by_local_policy: 'Запрещено настройками самой машины.',
  no_user_session: 'На машине никто не вошёл в систему.',
  no_privilege: 'Не хватает прав.',
  module_crashed: 'Модуль аварийно завершился.',
  too_many_tasks: 'У машины слишком много незаконченных задач.',
  bad_result: 'Модуль вернул неверный результат.',
  internal: 'Внутренняя ошибка.',
  too_large: 'Слишком большой запрос.',
  no_node_url: 'Сервер запущен без адреса для машин (--public-node-url).',
  bad_origin: 'Панель открыта не по тому адресу, который указан в настройках сервера.',
  busy: 'Сейчас занято, повторите чуть позже.',
  output_lost: 'Сервер не смог сохранить вывод.',
  bad_artifact: 'Модуль передал файл-результат с ошибкой.',
  artifact_quota: 'На сервере не осталось места для файлов-результатов. Они удаляются через сутки.',
  bad_sha256: 'Файл дошёл до сервера повреждённым: контрольная сумма не совпала. Загрузите его ещё раз.',
  quota: 'На сервере не осталось места для загружаемых файлов. Они удаляются через сутки.',
  no_build: 'На сервере нет сборки для этой системы. Загрузите её в разделе «Модули».',
  bad_module: 'Сервер не принял пакет.',
  version_exists: 'Эта версия уже загружена с другим содержимым. Поднимите номер версии.',
  no_neighbour: 'Будить некому: в той же домашней сети нет включённой машины с агентом.',
  already_online: 'Машина уже в сети.',
  no_terminal: 'Терминал уже закрыт.',
  module_busy: 'Модуль занят идущей задачей. Дождитесь её конца или отмените её, затем повторите.',
  update_pending: 'Агент ждёт перезапуска для обновления и новых задач не берёт. Дождитесь конца идущих задач или отмените их.',
  not_awaiting_input: 'Задача больше не ждёт файл.',
  bad_offset: 'Загрузка сбилась, повторите её.',
  offline: 'Машина не в сети: она не вышла на связь вовремя.',
  not_approved: 'Запрос не подтвердили вовремя, задача не выполнялась.',
  already_decided: 'Запрос уже закрыт.',
  agent_too_old: 'Программа на сервере слишком старая для установщика. Загрузите новую сборку агента в разделе «Модули».',
  up_to_date: 'На машине уже последняя версия агента.',
  no_display: 'На машине не нашлось монитора.',
  screen_locked: 'Экран заблокирован: пока пользователь не войдёт, он недоступен.',
  secure_desktop: 'Windows на той машине просит разрешение администратора. Ответить можно только на ней самой.',
  view_changed: 'Монитор на той машине изменился, нужен новый снимок.',
  stopped_by_user: 'На той машине нажали «Остановить». Управление экраном закрыто на 10 минут.',
  replaced: 'Экран открыли в другом месте, здесь показ закончен.',
  idle: 'Долго не было действий, показ экрана закончен.',
  unsupported: 'На этой системе управление экраном не работает.',
  secret_args: 'В этой команде скрытый текст: сохранить её или разрешить навсегда нельзя.',
  black_screen: 'Экран полностью чёрный: он выключен или закрыт от захвата.',
  no_assistant_module: 'На сервере нет модуля assistant для этой системы. Загрузите его в разделе «Модули».',
  button_only: 'Нейросеть подключается только кнопкой в разделе «Ассистент».',
  already_connected: 'Она уже подключается или подключена.',
  bad_code: 'Код подключения устарел или уже использован.',
  local_file: 'Не удалось записать файлы на том компьютере.',
  network: 'Программа на том компьютере не смогла связаться с панелью.',
  interrupted: 'Сервер перезапустился посреди подключения.',
  too_many_attempts: 'Слишком много попыток входа. Подождите 15 минут.',
};
/** Коды, у которых подробности от сервера или модуля говорят больше, чем наш текст. */
const DETAILED = new Set(['bad_args', 'internal', 'no_privilege', 'module_crashed', 'bad_result', 'bad_module', 'denied_by_local_policy', 'too_large', 'unknown_module', 'unknown_action', 'local_file', 'network']);

function byCode(code, message) {
  const known = CODES[code];
  const own = clean(message ?? '');
  if (!known) return own || clean(code);
  return own && DETAILED.has(code) ? `${known} ${own}` : known;
}

class ApiError extends Error {
  constructor(status, code, message, body) {
    super(message);
    Object.assign(this, { status, code, body });
  }
  get offline() { return this.status === 0 || (this.status >= 502 && this.status <= 504 && this.code === 'http'); }
  /** Сервер ещё не умеет эту часть. */
  get missing() { return this.status === 501 || this.status === 405 || this.code === 'not_supported'; }
}

/** Для запросов списка и `404` значит, что такого раздела ещё нет. */
const absent = (e) => e instanceof ApiError && (e.missing || e.status === 404);

function explain(e) {
  if (e?.name === 'AbortError') return 'Прервано.';
  if (!(e instanceof ApiError)) return e?.message || 'Неизвестная ошибка.';
  if (e.missing) return 'Пока недоступно: сервер этого ещё не умеет.';
  return e.code === 'http' ? `Сервер ответил ошибкой ${e.status}.` : e.code === 'offline' && e.status === 0 ? e.message : byCode(e.code, e.message);
}

let epoch = 0;

async function request(method, path, body, { signal, headers, timeout = 30000, auth = true } = {}) {
  for (;;) {
    const started = epoch;
    const limit = AbortSignal.timeout(timeout);
    const init = { method, headers: { ...headers }, credentials: 'same-origin', redirect: 'error', cache: 'no-store',
      signal: signal ? AbortSignal.any([signal, limit]) : limit };
    if (body instanceof Blob || body instanceof FormData) init.body = body;
    else if (body !== undefined && body !== null) {
      init.body = JSON.stringify(body);
      init.headers['Content-Type'] = 'application/json';
    }
    let r;
    try {
      r = await fetch(API + path, init);
    } catch (e) {
      if (signal?.aborted) throw new DOMException('Прервано', 'AbortError');
      link.failed();
      throw new ApiError(0, 'offline', limit.aborted ? 'Сервер не ответил вовремя.' : 'Нет связи с сервером.');
    }
    if (r.status === 401 && auth) {
      // Пока запрос шёл, вход мог уже обновиться.
      if (started === epoch) await signIn(true);
      continue;
    }
    if (!r.ok) {
      const data = await r.json().catch(() => null);
      const err = isObj(data?.error) ? data.error : null;
      const error = new ApiError(r.status, String(err?.code ?? 'http'), String(err?.message ?? ''), data);
      if (error.offline) link.failed(); else link.fine();
      throw error;
    }
    link.fine();
    return r;
  }
}

async function api(method, path, body, opt) {
  const r = await request(method, path, body, opt);
  opt?.onstatus?.(r.status);
  const text = await r.text().catch(() => { throw new ApiError(0, 'offline', 'Связь оборвалась.'); });
  if (!text) return {};
  try {
    return JSON.parse(text);
  } catch {
    throw new ApiError(r.status, 'bad_json', 'Сервер ответил не JSON.');
  }
}

// ---------- Общие данные ----------

const S = { grants: null, updates: null, machines: null, modules: null, approvals: null, tokens: null, rules: null, scripts: null, installers: null, pairings: null };
const failed = {};
let fileEnds;
const queue = {};

const loaders = {
  async machines() { return arr((await api('GET', '/machines')).machines).filter(isObj); },
  async modules() { return arr((await api('GET', '/modules')).modules).map(normalModule).filter(Boolean); },
  async approvals() {
    const r = await api('GET', '/approvals');
    S.rules = arr(r.rules);
    S.grants = arr(r.grants).filter(isObj);
    return arr(r.approvals).filter(isObj);
  },
  async tokens() {
    const all = arr((await api('GET', '/tokens')).tokens).filter(isObj);
    // О том, что срок файла вышел, сервер сам не сообщает.
    const next = Math.min(...all.map((t) => t.connect?.until ?? Infinity));
    clearTimeout(fileEnds);
    if (next < Infinity) {
      const left = next - nowS();
      // Срок по здешним часам вышел, а сервер так не считает: часы спешат.
      fileEnds = setTimeout(() => refresh('tokens'), (left > 0 ? left + 1 : 30) * 1000);
    }
    return all;
  },
  async updates() { return arr((await api('GET', '/agent-updates')).updates).filter((x) => isObj(x) && typeof x.target === 'string'); },
  async installers() { const r = await api('GET', '/installers'); return isObj(r) ? r : {}; },
  async pairings() { return arr((await api('GET', '/pairings')).pairings).filter(isObj); },
  async scripts() { return arr((await api('GET', '/scripts')).scripts).filter(isObj); },
};

/** Повторный вызов во время загрузки даёт ещё ровно одну загрузку после неё. */
function refresh(kind) {
  const q = (queue[kind] ??= { now: null, next: null });
  const run = async () => {
    try {
      S[kind] = await loaders[kind]();
      failed[kind] = null;
    } catch (e) {
      failed[kind] = e;
    }
    emit(kind);
  };
  const start = () => (q.now = run().finally(() => { q.now = null; }));
  if (!q.now) return start();
  return (q.next ??= q.now.then(() => { q.next = null; return start(); }));
}

function normalModule(row) {
  if (!isObj(row)) return null;
  let m = row.manifest;
  if (typeof m === 'string') { try { m = JSON.parse(m); } catch { m = null; } }
  m = { ...(isObj(m) ? m : {}), ...row };
  if (typeof m.name !== 'string') return null;
  return {
    name: m.name, title: typeof m.title === 'string' ? m.title : '', version: String(m.version ?? ''),
    target: String(m.target ?? ''), sha256: String(m.sha256 ?? ''), size: Number(m.size),
    signed: m.signed === true, uploaded: m.uploaded !== false, machine: Number.isInteger(m.machine) ? m.machine : null,
    actions: arr(m.actions).filter((a) => isObj(a) && typeof a.name === 'string').map((a) => ({
      name: a.name, title: typeof a.title === 'string' ? a.title : '',
      // Как в plugins.md: забытое поле не ослабляет защиту.
      dangerous: a.dangerous !== false || m.name === 'exec',
      interactive: a.interactive === true, input: a.input === 'file' ? 'file' : null,
      args: arr(a.args).filter((x) => isObj(x) && typeof x.name === 'string').map((x) => ({
        name: x.name, type: String(x.type ?? 'string'), required: x.required === true, secret: x.secret === true,
        title: typeof x.title === 'string' ? x.title : '',
      })),
    })),
  };
}

const machine = (id) => S.machines?.find((m) => m.id === id);
const machineName = (id) => clean(machine(id)?.name ?? `машина ${id}`);
const moduleOf = (m, name) => arr(m?.modules).find((x) => isObj(x) && x.name === name);
const isWin = (m) => m?.os === 'windows';
const isPhone = (m) => m?.os === 'android';
const osName = (m) => ({ windows: 'Windows', linux: 'Linux', macos: 'macOS', android: 'Android' }[m.os] ?? clean(m.os));

/** Описание ровно того файла, что стоит на машине: у другой версии действия могут значить иное. */
function manifestOf(installed, mid) {
  return arr(S.modules).find((x) => x.name === installed.name && x.sha256 && x.sha256 === installed.sha256 && (x.machine === null || x.machine === mid));
}

function fits(target, m) {
  const os = isWin(m) ? 'windows' : m.os;
  return target.split('-')[0] === m.arch && target.includes(`-${os}`);
}

/** Имя для человека и рядом настоящее имя: title пишет автор модуля. */
const named = (title, name) => (title ? [clean(title), ' ', h('code', null, clean(name))] : h('code', null, clean(name)));

const memory = new Map();
/** То, что должно пережить переход между вкладками одной машины. */
function keep(id) {
  if (!memory.has(id)) memory.set(id, {});
  return memory.get(id);
}

// ---------- Связь и живые события ----------

const link = {
  ws: null, tries: 0, timer: 0, state: 'start', live: false,
  fine() { if (this.state !== 'ok') { this.state = 'ok'; emit('link'); if (!this.live) this.retry(); } },
  failed() {
    if (this.state !== 'down') { this.state = 'down'; emit('link'); }
    this.later();
  },
  later() {
    if (this.timer) return;
    const wait = Math.min(30000, 1000 * 2 ** this.tries++) * (0.6 + Math.random() * 0.4);
    this.timer = setTimeout(() => { this.timer = 0; this.connect(); }, wait);
  },
  retry() { this.tries = 0; clearTimeout(this.timer); this.timer = 0; this.connect(); },
  connect() {
    if (!signedIn || this.ws) return;
    let opened = false;
    const ws = (this.ws = new WebSocket(wsUrl('/events')));
    ws.onopen = () => {
      opened = true;
      this.tries = 0;
      this.live = true;
      this.state = 'ok';
      emit('link');
      // Пока связи не было, события терялись.
      refreshAll();
    };
    ws.onmessage = (e) => {
      if (typeof e.data !== 'string') return;
      try { incoming(JSON.parse(e.data)); } catch { /* не JSON */ }
    };
    ws.onclose = async () => {
      if (this.ws !== ws) return;
      this.ws = null;
      this.live = false;
      emit('link');
      if (!signedIn) return;
      this.later();
      // Причину отказа WebSocket не сообщает: обычный запрос различит обрыв, конец сессии и отсутствие событий.
      if (opened || this.state !== 'ok') await refresh('machines');
    };
  },
  close() { signedIn = false; clearTimeout(this.timer); this.timer = 0; this.ws?.close(); this.ws = null; },
};

const wsUrl = (path) => `${location.protocol === 'https:' ? 'wss:' : 'ws:'}//${location.host}${API}${path}`;

function incoming(ev) {
  if (!isObj(ev)) return;
  const kind = String(ev.t ?? '');
  if (kind.startsWith('machine')) refresh('machines');
  else if (kind.startsWith('task')) emit('task', ev);
  else if (kind.startsWith('approval')) { refresh('approvals'); emit('task', ev); }
  else if (kind.startsWith('token') || kind.startsWith('llm')) { refresh('tokens'); refresh('approvals'); }
  else if (kind.startsWith('script')) refresh('scripts');
  else if (kind.startsWith('pairing')) refresh('pairings');
  else if (kind.startsWith('installer')) refresh('installers');
  else if (kind.startsWith('module')) { refresh('modules'); refresh('machines'); }
}

function refreshAll() {
  for (const kind of ['machines', 'approvals', 'tokens', 'modules', 'pairings']) {
    // О чём сервер ещё не знает, не спрашиваем каждые 15 секунд.
    if (!failed[kind] || !absent(failed[kind]) || link.live) refresh(kind);
  }
  emit('task', {});
}

setInterval(() => { if (signedIn && !link.live && link.state === 'ok' && !document.hidden) refreshAll(); }, 15000);
document.addEventListener('visibilitychange', () => {
  if (document.hidden || !signedIn) return;
  if (link.live) refreshAll(); else link.retry();
});
addEventListener('online', () => { if (signedIn && !link.live) link.retry(); });

// ---------- Диалоги и сообщения ----------

const toasts = h('div', { class: 'toasts', role: 'status', 'aria-live': 'polite' });

function toast(text, bad, ms = bad ? 8000 : 3000) {
  const el = h('div', { class: bad ? 'toast bad' : 'toast' }, text);
  // Модальный диалог закрывает всё под собой, поэтому сообщение показываем внутри него.
  const top = [...document.querySelectorAll('dialog[open]')].pop();
  (top || document.body).append(toasts);
  toasts.append(el);
  setTimeout(() => el.remove(), ms);
}

let dialogs = 0;

/**
 * Модальное окно. `submit` может бросить ошибку: она покажется внутри, окно останется.
 * Возвращает результат `submit` (или true) либо undefined, если окно закрыли.
 */
function dialog({ title, body, ok = 'Готово', cancel = 'Отмена', danger, submit, wide, onclose }) {
  return new Promise((done) => {
    let result;
    const id = `dlg${++dialogs}`;
    const error = h('p', { class: 'error', role: 'alert', hidden: true });
    const okBtn = ok && h('button', { type: 'submit', class: danger ? 'danger solid' : 'primary' }, ok);
    const noBtn = h('button', { type: 'button', onclick: () => box.close() }, cancel);
    const form = h('form', {
      novalidate: true,
      async onsubmit(e) {
        e.preventDefault();
        if (!okBtn || okBtn.disabled) return;
        okBtn.disabled = true;
        error.hidden = true;
        try {
          result = submit ? ((await submit()) ?? true) : true;
          box.close();
        } catch (e2) {
          error.textContent = explain(e2);
          error.hidden = false;
          okBtn.disabled = false;
        }
      },
    }, h('h2', { id }, title), h('div', { class: 'dlg-body' }, body), error, h('div', { class: 'row end' }, noBtn, okBtn));
    const box = h('dialog', { 'aria-labelledby': id, class: wide ? 'wide' : null }, form);
    box.addEventListener('close', () => {
      if (box.contains(toasts)) document.body.append(toasts);
      box.remove();
      onclose?.();
      done(result);
    });
    document.body.append(box);
    box.showModal();
    // У опасного вопроса Enter сразу после открытия не должен ничего удалить.
    (danger ? noBtn : box.querySelector('.dlg-body :is(input, textarea, select)') || okBtn || noBtn).focus();
  });
}

const confirmBox = (title, body, ok, submit) => dialog({ title, body, ok, danger: true, submit });

function field(label, input, hint) {
  const id = `f${++dialogs}`;
  input.id = id;
  if (hint) input.setAttribute('aria-describedby', `${id}h`);
  return h('div', { class: 'field' }, h('label', { for: id }, label), input, hint && h('p', { class: 'hint', id: `${id}h` }, hint));
}

function check(label, props) {
  const box = h('input', { type: 'checkbox', ...props });
  const el = h('label', { class: 'check' }, box, h('span', null, label));
  return { el, box };
}

const select = (options, value, props) =>
  h('select', { ...props, value }, options.map(([v, text]) => h('option', { value: v }, text)));

/** Кнопка, которая на время работы выключается и сама показывает ошибку. */
function button(text, act, cls) {
  const b = h('button', {
    type: 'button', class: cls,
    async onclick() {
      b.disabled = true;
      try { await act(b); } catch (e) { if (e?.name !== 'AbortError') toast(explain(e), true); }
      b.disabled = false;
    },
  }, text);
  return b;
}

/** Тему помнит theme.js, кнопка называет ту, которую включит. */
function themeButton() {
  const b = h('button', { type: 'button', class: 'quiet', onclick: () => window.theme.set(!window.theme.light) });
  const draw = () => { b.textContent = window.theme.light ? 'Тёмная тема' : 'Светлая тема'; };
  addEventListener('theme', draw);
  draw();
  return b;
}

const note = (...kids) => h('div', { class: 'note' }, kids);
const soon = (what) => note(h('strong', null, 'Пока недоступно. '), what);

/** Единый вид «загрузка / нет такого раздела / ошибка». Возвращает null, если показывать нечего. */
function stateOf(kind, what) {
  const e = failed[kind];
  if (e && absent(e)) return soon(what);
  if (e && !S[kind]) return note(h('strong', null, 'Не загрузилось. '), explain(e), ' ', button('Повторить', () => refresh(kind)));
  if (!S[kind]) return h('p', { class: 'muted' }, 'Загрузка…');
  return null;
}

// ---------- Вход ----------

let signedIn = false;
let signing = null;

function signIn(expired) {
  return (signing ??= new Promise((done) => {
    const error = h('p', { class: 'error', role: 'alert', hidden: true });
    const password = h('input', { type: 'password', name: 'password', autocomplete: 'current-password', required: true });
    const totp = h('input', { name: 'totp', inputmode: 'numeric', autocomplete: 'one-time-code', maxlength: 7, required: true, class: 'code' });
    const go = h('button', { type: 'submit', class: 'primary' }, 'Войти');
    const again = expired && signedIn;
    const fail = (text, el) => { error.textContent = text; error.hidden = false; el?.focus(); };
    const box = h('dialog', { class: 'login', 'aria-labelledby': 'login-title' }, h('form', {
      novalidate: true,
      async onsubmit(e) {
        e.preventDefault();
        const code = totp.value.replace(/\D/g, '');
        if (!password.value) return fail('Введите пароль.', password);
        if (code.length !== 6) return fail('Код состоит из шести цифр.', totp);
        go.disabled = true;
        error.hidden = true;
        try {
          await api('POST', '/login', { password: password.value, totp: code }, { auth: false });
          epoch++;
          signedIn = true;
          signing = null;
          box.remove();
          done();
          link.retry();
        } catch (e2) {
          totp.value = '';
          fail(e2.code === 'bad_credentials' ? 'Неверный пароль или код. Каждый код срабатывает один раз: дождитесь следующего.' : explain(e2),
            e2.code === 'bad_credentials' ? totp : null);
        }
        go.disabled = false;
      },
    },
    h('h1', { id: 'login-title' }, 'Astward Remote'),
    h('p', { class: 'muted' }, again ? 'Сессия закончилась. Войдите снова: открытое и введённое не пропадёт.' : 'Управление своими компьютерами.'),
    // Менеджерам паролей нужно имя, хотя сервер его не спрашивает.
    h('input', { class: 'sr', name: 'username', autocomplete: 'username', value: 'homectl', tabindex: -1, 'aria-hidden': 'true', readonly: true }),
    field('Пароль', password), field('Код из приложения', totp), error, go, themeButton()));
    box.addEventListener('cancel', (e) => e.preventDefault());
    // Повторный Esc браузер закрывает уже без спроса.
    box.addEventListener('close', () => { if (box.isConnected) box.showModal(); });
    document.body.append(box);
    box.showModal();
    password.focus();
  }));
}

async function signOut() {
  const open = [...terminals.values()].some((t) => t.active) || uploads.some((u) => u.busy);
  if (open && !(await confirmBox('Выйти?', h('p', null, 'Открытые терминалы закроются, загрузка файлов прервётся.'), 'Выйти'))) return;
  await api('POST', '/logout');
  link.close();
  leaving = true;
  store('sessionStorage', 'hc.terms', null);
  location.replace('/');
}

let leaving = false;
addEventListener('beforeunload', (e) => { if (!leaving && uploads.some((u) => u.busy)) e.preventDefault(); });

// ---------- Задачи ----------

const STATES = {
  awaiting_input: ['ждёт файл', 'wait'], pending_approval: ['ждёт подтверждения', 'wait'], queued: ['в очереди', 'wait'],
  sent: ['отправлена', 'run'], running: ['выполняется', 'run'], ok: ['готово', 'ok'], error: ['ошибка', 'bad'],
  cancelled: ['отменена', 'off'], timeout: ['не уложилась в срок', 'bad'], lost: ['связь с машиной оборвалась', 'bad'],
  expired: ['срок вышел', 'off'], denied: ['отклонена', 'off'],
};

const EXPIRED = { offline: 'машина не в сети', not_approved: 'не подтвердили вовремя' };
const badge = (state, error) => {
  let [text, cls] = STATES[state] ?? [clean(state), 'off'];
  if (state === 'expired') text = EXPIRED[error?.code ?? error] ?? text;
  return h('span', { class: `badge ${cls}` }, text);
};

class TaskFailed extends Error {
  constructor(task) {
    const e = task.error;
    const text = isObj(e) ? byCode(e.code, e.message) : `Задача: ${STATES[task.state]?.[0] ?? clean(task.state)}.`;
    super(text);
    this.task = task;
  }
}

/** Ждёт конца задачи. Событие будит раньше таймера, но не чаще раза в 150 мс. */
async function follow(id, { signal, update } = {}) {
  let delay = 150;
  let seen = '';
  for (;;) {
    let t = null;
    try {
      t = await api('GET', `/tasks/${id}`, null, { signal });
    } catch (e) {
      if (!e.offline) throw e;
    }
    if (t) {
      update?.(t);
      if (FINAL.has(t.state)) return t;
      const size = (t.stdout?.length ?? 0) + (t.stderr?.length ?? 0);
      const mark = `${t.state} ${size}`;
      const idle = t.state === 'queued' || t.state === 'pending_approval' || t.state === 'awaiting_input';
      // Ответ приносит весь вывод целиком, поэтому большой спрашиваем реже.
      const cap = idle ? 4000 : size > 200000 ? 2500 : 1000;
      delay = mark === seen ? Math.min(delay * 1.6, cap) : Math.min(250, cap);
      if (size > 200000) delay = 2500;
      seen = mark;
    } else delay = 2000;
    await sleep(150, signal);
    await wake(id, delay, signal);
  }
}

async function wake(id, ms, signal) {
  const done = new AbortController();
  const hit = new Promise((ok) => on('task', (ev) => { if (ev.id === id) ok(); }, done.signal));
  await Promise.race([hit, sleep(ms, signal)]).finally(() => done.abort());
}

/** Запросы без ответа: задача могла создаться. Повтор того же действия идёт с прежним номером. */
const unanswered = new Map();
/** Их повтор безвреден, а прежняя задача принесла бы устаревший ответ. */
const HARMLESS = new Set(['files.list', 'files.stat', 'files.read', 'processes.list', 'screenshot.list', 'screenshot.capture', 'exec.shell',
  'screen.info', 'screen.look', 'screen.wait', 'screen.view', 'screen.control']);

/** Позже то же действие скорее новое, чем повтор: прежний номер вернул бы старую задачу. */
const REPEAT_S = 600;

async function tellOld(id) {
  const t = await api('GET', `/tasks/${id}`).catch(() => null);
  toast(`Новая задача не создана: это задача${t?.created_at ? ` от ${when(t.created_at)}` : ', созданная раньше'}. Чтобы выполнить ещё раз, повторите.`, false, 8000);
}

/** С тем же `request_id` сервер возвращает уже созданную задачу, а не делает вторую. */
async function create(spec, signal) {
  const key = JSON.stringify(spec);
  const old = unanswered.get(key);
  unanswered.delete(key);
  const again = old && nowS() - old.at < REPEAT_S;
  const request_id = again ? old.request_id
    : [...crypto.getRandomValues(new Uint8Array(16))].map((b) => b.toString(16).padStart(2, '0')).join('');
  let lost = false;
  let status;
  try {
    for (let pause = 1000; ; pause *= 2) {
      try {
        const r = await api('POST', '/tasks', { ...spec, request_id }, { signal, onstatus(s) { status = s; } });
        lost = false;
        const id = r.id ?? arr(r.tasks)[0]?.id;
        if (again && status === 200 && id) tellOld(id);
        return r;
      } catch (e) {
        lost = e.offline || e.name === 'AbortError' || e.code === 'bad_json';
        if (!e.offline || pause > 4000) throw e;
      }
      await sleep(pause, signal);
    }
  } catch (e) {
    if (!lost || HARMLESS.has(`${spec.module}.${spec.action}`)) throw e;
    unanswered.set(key, { request_id, at: again ? old.at : nowS() });
    if (e.name === 'AbortError') throw e;
    throw new ApiError(0, 'offline', `${e.status ? `Сервер ответил ошибкой ${e.status}.` : e.message} Задача могла создаться: проверьте в разделе «Задачи». Если в ближайшие минуты повторить, ничего не меняя, второй не будет.`);
  }
}

/** Создаёт задачу, ждёт и возвращает её; неудачный итог бросает `TaskFailed`. */
async function run(machineId, module, action, args = {}, { signal, ...extra } = {}) {
  return settle(await create({ machine: machineId, module, action, args, ...extra }, signal), signal);
}

async function settle({ id }, signal) {
  const t = await follow(id, { signal });
  if (t.state !== 'ok') throw new TaskFailed(t);
  return t;
}

const artifactUrl = (id, name) => `${API}/tasks/${id}/artifacts/${encodeURIComponent(name)}`;

function save(id, name) {
  const a = h('a', { href: artifactUrl(id, name), download: name });
  document.body.append(a);
  a.click();
  a.remove();
}

/** Картинкой считаем только то, что ею начинается: тип от модуля ничего не значит. */
async function pictureUrl(id, name, signal) {
  const blob = await (await request('GET', `/tasks/${id}/artifacts/${encodeURIComponent(name)}`, null, { signal, timeout: 120000 })).blob();
  const b = new Uint8Array(await blob.slice(0, 12).arrayBuffer());
  const text = String.fromCharCode(...b);
  const type = text.startsWith('\x89PNG') ? 'image/png' : b[0] === 0xff && b[1] === 0xd8 ? 'image/jpeg'
    : text.startsWith('RIFF') && text.endsWith('WEBP') ? 'image/webp' : text.startsWith('BM') ? 'image/bmp' : null;
  if (!type) throw new Error('Это не картинка: доступно только скачивание.');
  return URL.createObjectURL(new Blob([blob], { type }));
}

function argList(args) {
  const rows = Object.entries(isObj(args) ? args : {});
  if (!rows.length) return h('p', { class: 'muted' }, 'Без параметров');
  return h('dl', { class: 'args' }, rows.map(([k, v]) => [
    h('dt', null, clean(k)), h('dd', null, h('pre', null, clean(typeof v === 'string' ? v : JSON.stringify(v, null, 1)))),
  ]));
}

const BUTTONS = { left: '', right: 'правой кнопкой ', middle: 'средней кнопкой ' };
const TIMES = { 1: '', 2: 'дважды ', 3: 'трижды ' };
const times = (n) => count(n, 'раз', 'раза', 'раз');

/** Текст, который введёт ассистент. Enter показан отдельно: в окне команд он запускает набранное. */
function typing(text, hide, masked) {
  if (masked && text === '•••') return 'ввести текст (скрыт)';
  const show = () => h('code', { class: 'pre' }, text.split(/([\n\t])/).map((p) => (p === '\n' ? h('kbd', null, 'Enter') : p === '\t' ? h('kbd', null, 'Tab') : clean(p))));
  if (!hide) return ['ввести: ', show()];
  const pressed = [['\n', 'Enter'], ['\t', 'Tab']].map(([c, name]) => {
    const n = text.split(c).length - 1;
    return !n ? '' : n === 1 && text.endsWith(c) ? `, в конце ${name}` : `, ${name} нажмётся ${times(n)}`;
  });
  const box = h('span', null, `ввести скрытый текст, ${count([...text].length, 'знак', 'знака', 'знаков')}`, pressed, ' ', h('button', { type: 'button', onclick: () => fill(box, 'ввести скрытый текст: ', show()) }, 'Показать'));
  return box;
}

/** Шаг `screen.act` словами. Показанное поле вычёркивается, остаток печатается как есть: владелец видит всё. */
function stepText(s, masked) {
  const raw = (v) => h('code', null, clean(JSON.stringify(v)));
  if (!isObj(s)) return raw(s);
  const left = { ...s };
  const take = (name, fits) => {
    if (!Object.hasOwn(left, name) || !fits(left[name])) return undefined;
    const v = left[name];
    delete left[name];
    return v;
  };
  const text = (name) => take(name, (v) => typeof v === 'string');
  const int = (name) => take(name, Number.isInteger);
  const some = (name) => take(name, (v) => Number.isInteger(v) && v !== 0);
  const xy = (x, y) => `${int(x) ?? '?'}, ${int(y) ?? '?'}`;
  const how = () => BUTTONS[take('button', (v) => typeof v === 'string' && Object.hasOwn(BUTTONS, v)) ?? 'left'];
  const words = () => {
    switch (text('do')) {
      case 'move': return ['навести мышь на ', xy('x', 'y')];
      case 'click': {
        const n = int('count') ?? 1;
        const hold = text('hold');
        return ['щёлкнуть ', TIMES[n] ?? `${times(n)} `, how(), hold !== undefined && ['с зажатой ', h('kbd', null, clean(hold)), ' '], xy('x', 'y')];
      }
      case 'drag': {
        const ms = int('ms');
        return ['перетащить ', how(), 'из ', xy('x', 'y'), ' в ', xy('to_x', 'to_y'), ms !== undefined && ` за ${ms / 1000} с`];
      }
      case 'scroll': {
        const [dx, dy] = [some('dx'), some('dy')];
        return ['прокрутить', dy && ` ${dy > 0 ? 'вниз' : 'вверх'} на ${Math.abs(dy)}`, dx && ` ${dx > 0 ? 'вправо' : 'влево'} на ${Math.abs(dx)}`, ' в точке ', xy('x', 'y')];
      }
      case 'key': {
        const n = int('count') ?? 1;
        return ['нажать ', h('kbd', null, clean(text('keys') ?? '?')), n !== 1 && ` ${times(n)}`];
      }
      case 'text': {
        const hide = take('hide', (v) => typeof v === 'boolean');
        const typed = text('text');
        return typed === undefined ? 'ввести текст' : typing(typed, hide, masked);
      }
      case 'wait': {
        const until = take('until', (v) => v === 'still' || v === 'change');
        const ms = int('ms');
        if (!until) return ['подождать', ms !== undefined && ` ${ms / 1000} с`];
        const area = text('area');
        return ['дождаться, пока ', area === undefined ? 'экран' : `область ${clean(area)}`, until === 'still' ? ' замрёт' : ' изменится', ms !== undefined && `, не дольше ${ms / 1000} с`];
      }
      case 'expect': return ['проверить, что открыто окно «', bdi(text('window') ?? '?'), '», иначе остановиться'];
      default: return null;
    }
  };
  const known = words();
  if (!known) return raw(s);
  return [known, Object.keys(left).length > 0 && [' и ещё ', raw(left)]];
}

/** Параметры задачи; шаги управления экраном словами. */
function taskArgs({ module, action, args, secret }) {
  let steps = null;
  if (module === 'screen' && action === 'act' && typeof args?.steps === 'string') try { steps = JSON.parse(args.steps); } catch { /* покажем как есть */ }
  if (!Array.isArray(steps)) return argList(args);
  const { steps: _, ...rest } = args;
  return [h('ol', { class: 'steps' }, steps.map((s) => h('li', null, stepText(s, secret === true)))), Object.keys(rest).length > 0 && argList(rest)];
}

/** Живой вид одной задачи. `full` добавляет параметры и повтор: для отдельной страницы. */
function taskView(id, { signal, full, onend }) {
  const head = h('div', { class: 'row' });
  const params = h('div');
  const out = h('pre', { class: 'out', tabindex: 0, 'aria-label': 'Вывод', hidden: true });
  const tail = h('div', { class: 'stack' });
  const el = h('section', { class: 'task', 'aria-live': 'off' }, head, params, out, tail);
  const shown = { stdout: '', stderr: '' };
  const parts = { stdout: h('span'), stderr: h('span', { class: 'err' }) };
  out.append(parts.stdout, parts.stderr);
  let first = true;

  const output = (t) => {
    const atEnd = out.scrollHeight - out.scrollTop - out.clientHeight < 40;
    for (const s of ['stdout', 'stderr']) {
      const text = printable(String(t[s] ?? ''));
      if (text === shown[s]) continue;
      if (text.startsWith(shown[s])) parts[s].append(document.createTextNode(text.slice(shown[s].length)));
      else parts[s].textContent = text;
      shown[s] = text;
    }
    out.hidden = !shown.stdout && !shown.stderr;
    if (atEnd) out.scrollTop = out.scrollHeight;
  };

  const update = (t) => {
    const end = FINAL.has(t.state);
    const kids = [badge(t.state, t.error)];
    if (end && Number.isInteger(t.exit_code) && t.exit_code !== 0) kids.push(h('span', { class: 'muted' }, `код ${t.exit_code}`));
    if (full) kids.push(h('span', { class: 'muted' }, timeEl(t.created_at)));
    kids.push(h('span', { class: 'grow' }));
    if (!end) kids.push(button('Отменить', () => api('DELETE', `/tasks/${id}`)));
    if (end && (shown.stdout || t.stdout)) kids.push(button('Копировать вывод', () => copy(shown.stdout)));
    if (!full) kids.push(h('a', { class: 'btn', href: `#/tasks/${id}` }, `Задача ${id}`));
    // Кнопка под пальцем не должна пересоздаваться на каждый опрос.
    const mark = `${t.state}|${t.exit_code}`;
    if (head.dataset.mark !== mark) { head.dataset.mark = mark; fill(head, kids); }
    if (full && first) {
      fill(params, h('h2', null, 'Что выполнено'), h('p', null, 'Модуль ', h('code', null, clean(t.module)), ', действие ', h('code', null, clean(t.action)),
        ', машина ', machine(t.machine) ? h('a', { href: `#/m/${t.machine}` }, bdi(machineName(t.machine))) : machineName(t.machine),
        t.run_as === 'system' ? ', от имени системы' : ''), taskArgs(t), t.secret && h('p', { class: 'muted' }, 'Введённый текст в журнале не хранится.'));
    }
    first = false;
    output(t);
    if (!end) return;
    const bits = [];
    if (t.error) bits.push(h('p', { class: 'error' }, new TaskFailed(t).message));
    if (t.truncated?.stdout || t.truncated?.stderr) bits.push(h('p', { class: 'muted' }, 'Вывод длиннее 1 МБ, остаток не сохранён.'));
    if (t.result !== null && t.result !== undefined) {
      const text = typeof t.result === 'string' ? t.result : JSON.stringify(t.result, null, 2);
      bits.push(h('details', { open: text.length < 2000 }, h('summary', null, 'Результат'), h('pre', { class: 'out', tabindex: 0 }, clean(text))));
    }
    const files = arr(t.artifacts).filter((a) => isObj(a) && typeof a.name === 'string');
    if (files.length) bits.push(h('ul', { class: 'list' }, files.map((a) => fileRow(id, a, signal))));
    if (t.state === 'ok' && !bits.length && out.hidden) bits.push(h('p', { class: 'muted' }, 'Выполнено, вывода нет.'));
    fill(tail, bits);
  };

  follow(id, { signal, update }).then((t) => onend?.(t), (e) => {
    if (e?.name === 'AbortError') return;
    fill(head, h('p', { class: 'error' }, e.status === 404 ? 'Такой задачи нет: она удалена или ещё не создана.' : explain(e)));
  });
  return el;
}

function fileRow(id, a, signal) {
  const view = h('div');
  const open = /\.(png|jpe?g|webp|bmp)$/i.test(a.name) && button('Показать', async (b) => {
    const url = await pictureUrl(id, a.name, signal);
    signal?.addEventListener('abort', () => URL.revokeObjectURL(url));
    fill(view, h('img', { src: url, alt: 'Файл-результат', class: 'shot' }));
    b.hidden = true;
  });
  return h('li', null, h('div', { class: 'row' }, bdi(a.name, 'grow wrap'), h('span', { class: 'muted' }, bytes(a.size)), open,
    button('Скачать', () => save(id, a.name))), view);
}

// ---------- Загрузка файлов ----------

const uploads = [];
const PENDING = 'hc.uploads';
const pending = () => arr(store('localStorage', PENDING)).filter((p) => isObj(p) && nowS() - p.at < 86400);

function remember(u, on_) {
  const rest = pending().filter((p) => p.task !== u.task);
  if (on_) rest.push({ task: u.task, machine: u.machine, path: u.path, name: u.file.name, size: u.file.size, mtime: u.file.lastModified, overwrite: u.args.overwrite === true, at: nowS() });
  store('localStorage', PENDING, rest);
}

function upload({ machine: m, module = 'files', action = 'write', args, label, file, run_as }) {
  // Тот же файл на тот же путь продолжает начатую загрузку, в том числе после перезагрузки страницы.
  let old = module === 'files' && !run_as && pending().find((p) => p.machine === m && p.path === args.path && p.name === file.name
    && p.size === file.size && p.mtime === file.lastModified && !uploads.some((u) => u.task === p.task));
  if (old && old.overwrite !== (args.overwrite === true)) {
    // Ответ про замену изменился, а в начатой задаче остался прежний.
    const { task } = old;
    store('localStorage', PENDING, pending().filter((p) => p.task !== task));
    api('DELETE', `/tasks/${task}`).catch(() => {});
    old = null;
  }
  const u = { machine: m, module, action, args, path: label, file, run_as, sent: 0, task: old ? old.task : null, busy: true, text: 'ждёт очереди', ac: new AbortController() };
  uploads.push(u);
  emit('uploads');
  pump();
  return u;
}

let pumping = false;
async function pump() {
  if (pumping) return;
  pumping = true;
  for (let u; (u = uploads.find((x) => x.busy)); ) {
    const say = (text) => { u.text = text; emit('uploads'); };
    try {
      await send(u, say);
      say('готово');
      u.ok = true;
      emit('uploaded', u);
    } catch (e) {
      u.bad = !u.stopped;
      say(u.stopped ? 'отменено' : explain(e));
      if (e instanceof TaskFailed || e.status === 404) { remember(u, false); u.task = null; }
    }
    u.busy = false;
    emit('uploads');
  }
  pumping = false;
}

async function send(u, say) {
  const { signal } = u.ac;
  const size = u.file.size;
  if (!u.task) {
    const input = { size };
    if (size <= HASH_LIMIT && crypto.subtle) {
      say('считаем контрольную сумму');
      const sum = await crypto.subtle.digest('SHA-256', await u.file.arrayBuffer().catch(() => { throw new Error('Файл не читается: возможно, он изменился или удалён.'); }));
      input.sha256 = [...new Uint8Array(sum)].map((b) => b.toString(16).padStart(2, '0')).join('');
    }
    const spec = { machine: u.machine, module: u.module, action: u.action, args: u.args, input };
    if (u.run_as) spec.run_as = u.run_as;
    u.task = (await create(spec, signal)).id;
    if (u.module === 'files') remember(u, true);
  }
  let offset = null;
  let stuck = 0;
  let pause = 1000;
  while (offset === null || offset < size) {
    try {
      if (offset === null) {
        const t = await api('GET', `/tasks/${u.task}`, null, { signal });
        if (t.state !== 'awaiting_input') break;
        offset = Number((await api('GET', `/tasks/${u.task}/input`, null, { signal })).offset) || 0;
        if (offset >= size) break;
      }
      u.sent = offset;
      say('передаём на сервер');
      const end = Math.min(offset + CHUNK, size);
      const r = await api('PUT', `/tasks/${u.task}/input`, u.file.slice(offset, end), {
        signal, timeout: 180000,
        headers: { 'Content-Range': `bytes ${offset}-${end - 1}/${size}`, 'Content-Type': 'application/octet-stream' },
      });
      const next = Number.isInteger(r.offset) ? r.offset : end;
      stuck = next > offset ? 0 : stuck + 1;
      offset = next;
      pause = 1000;
    } catch (e) {
      if (e.status === 409 && Number.isInteger(e.body?.offset)) {
        stuck++;
        offset = e.body.offset;
      } else if (e.status === 409) {
        // Прежний кусок ещё пишется или файл уже принят: выяснит следующий круг.
        stuck++;
        await sleep(1000, signal);
        offset = null;
      } else if (e.offline) {
        say('нет связи, продолжим сами');
        await sleep(pause, signal);
        pause = Math.min(pause * 2, 15000);
        offset = null;
      } else throw e;
    }
    if (stuck > 5) throw new Error('Сервер не принимает файл: загрузка не сдвигается.');
  }
  u.sent = size;
  say('сервер передаёт на машину');
  const t = await follow(u.task, { signal });
  remember(u, false);
  if (t.state !== 'ok') throw new TaskFailed(t);
}

function stopUpload(u) {
  u.stopped = true;
  u.busy = false;
  u.ac.abort();
  if (u.task) { remember(u, false); api('DELETE', `/tasks/${u.task}`).catch(() => {}); }
}

function uploadRow(u) {
  const part = u.file.size ? u.sent / u.file.size : u.ok ? 1 : 0;
  return h('li', null,
    h('div', { class: 'row' }, h('span', { class: 'grow wrap' }, bdi(u.path)),
      u.busy ? button('Прервать', () => stopUpload(u)) : [
        u.bad && button('Повторить', () => { u.busy = true; u.bad = false; u.ac = new AbortController(); emit('uploads'); pump(); }),
        button('Убрать', () => { uploads.splice(uploads.indexOf(u), 1); emit('uploads'); }, 'quiet')]),
    u.busy && h('progress', { max: 1, value: part, 'aria-label': `Загрузка: ${clean(u.file.name)}` }),
    h('p', { class: u.bad ? 'error' : 'muted' }, u.text, u.busy && u.sent > 0 ? `, ${bytes(u.sent)} из ${bytes(u.file.size)}` : ''));
}

// ---------- Терминал ----------

const terminals = new Map();
const KEEP = 256 * 1024;

/** Сессия живёт отдельно от вкладки: переход к файлам и обратно её не рвёт. */
class Session {
  constructor(m) {
    this.machine = m;
    this.log = [];
    this.logSize = 0;
    this.sink = null;
    this.state = 'start';
    this.text = 'Подключение…';
    this.cols = 80;
    this.rows = 24;
  }
  get active() { return ['start', 'live', 'retry'].includes(this.state); }

  set(state, text) {
    this.state = state;
    this.text = text;
    const saved = store('sessionStorage', 'hc.terms') || {};
    if (this.active && this.task) saved[this.machine] = this.task; else delete saved[this.machine];
    store('sessionStorage', 'hc.terms', saved);
    emit('terminal', this.machine);
  }

  async start(run_as) {
    try {
      const spec = { machine: this.machine, module: 'exec', action: 'shell', args: { cols: this.cols, rows: this.rows }, timeout_ms: null };
      if (run_as) spec.run_as = run_as;
      const r = await create(spec);
      this.task = r.id;
      if (this.closed) return void api('DELETE', `/tasks/${r.id}`).catch(() => {});
      if (FINAL.has(r.state)) return this.ended();
      this.newborn = true;
      this.connect();
    } catch (e) {
      this.set('error', explain(e));
    }
  }

  connect() {
    const ws = (this.ws = new WebSocket(wsUrl(`/tasks/${this.task}/stream`)));
    ws.binaryType = 'arraybuffer';
    let fresh = true;
    // На повтор xterm отвечать не должен, а запросы только что запущенной оболочки ждут ответа.
    let replay = !this.newborn;
    ws.onopen = () => {
      this.lostAt = 0;
      this.tries = 0;
      this.set('live', '');
      this.resize(this.cols, this.rows, true);
    };
    ws.onmessage = (e) => {
      if (typeof e.data === 'string') {
        let m;
        try { m = JSON.parse(e.data); } catch { return; }
        if (!isObj(m)) return;
        if (m.t === 'replayed') replay = false;
        if (m.t === 'done') this.ended(m);
        return;
      }
      if (fresh) {
        // При повторном подключении сервер присылает последние 256 КиБ заново.
        fresh = false;
        this.newborn = false;
        this.log = [];
        this.logSize = 0;
        this.sink?.reset();
      }
      const data = new Uint8Array(e.data);
      if (data[0] !== 1 && data[0] !== 2) return;
      this.push(data.subarray(1), replay);
    };
    ws.onclose = (e) => {
      if (this.ws !== ws || !this.active) return;
      this.ws = null;
      this.lostAt ||= Date.now();
      // 4001: сессию забрала другая вкладка, спорить с ней нельзя.
      if (e.code === 4001) return this.asked();
      if (Date.now() - this.lostAt > 60000) return this.asked();
      this.set('retry', 'Связь оборвалась, подключаемся снова…');
      this.tries = (this.tries ?? 0) + 1;
      this.later();
    };
  }

  later() {
    this.timer = setTimeout(async () => {
      // Пока связи не было, терминал мог закончиться: тогда подключаться уже не к чему.
      const t = await api('GET', `/tasks/${this.task}`).catch((e) => e);
      if (this.state !== 'retry') return;
      if (FINAL.has(t.state)) return void this.ended(t);
      if (!(t instanceof ApiError)) return this.connect();
      if (!t.offline || Date.now() - this.lostAt > 60000) return this.set('error', explain(t));
      this.tries++;
      this.later();
    }, Math.min(5000, 400 * 2 ** this.tries));
  }

  /** Почему закрылось, знает только сама задача. */
  async asked() {
    try {
      const t = await api('GET', `/tasks/${this.task}`);
      if (FINAL.has(t.state)) this.ended(t);
      else this.set('parked', 'Терминал отключён: возможно, он открыт в другом окне.');
    } catch (e) {
      this.set('error', absent(e) ? 'Пока недоступно: сервер ещё не умеет терминал.' : explain(e));
    }
  }

  async ended(m) {
    const t = m?.error || m?.state ? m : await api('GET', `/tasks/${this.task}`).catch(() => null);
    this.set('ended', isObj(t?.error) ? new TaskFailed(t).message : t?.state === 'expired' ? CODES.offline : 'Терминал закрыт.');
    this.ws?.close();
  }

  push(data, replay) {
    this.log.push(data);
    this.logSize += data.length;
    while (this.logSize > KEEP && this.log.length > 1) this.logSize -= this.log.shift().length;
    this.sink?.write(data, replay);
  }

  input(data) {
    if (this.ws?.readyState !== 1) return;
    const b = typeof data === 'string' ? new TextEncoder().encode(data) : data;
    for (let i = 0; i < b.length; i += 32768) {
      const part = b.subarray(i, i + 32768);
      const f = new Uint8Array(part.length + 1);
      f.set(part, 1);
      this.ws.send(f);
    }
  }

  resize(cols, rows, force) {
    if (!force && cols === this.cols && rows === this.rows) return;
    Object.assign(this, { cols, rows });
    if (this.ws?.readyState === 1) this.ws.send(JSON.stringify({ t: 'resize', cols, rows }));
  }

  close() {
    this.closed = true;
    clearTimeout(this.timer);
    if (this.task && this.active) api('DELETE', `/tasks/${this.task}`).catch(() => {});
    this.set('ended', 'Терминал закрыт.');
    this.ws?.close();
  }
}

let xterm = null;
function loadXterm() {
  const script = (name) => new Promise((ok, no) => {
    document.head.append(h('script', { src: `/assets/vendor/${name}`, onload: ok, onerror: () => no(new Error(name)) }));
  });
  return (xterm ??= (async () => {
    document.head.append(h('link', { rel: 'stylesheet', href: '/assets/vendor/xterm.css' }));
    await script('xterm.js');
    await script('addon-fit.js');
    if (!window.Terminal || !window.FitAddon) throw new Error('xterm');
  })().catch((e) => { xterm = null; throw e; }));
}

function termTheme() {
  const css = getComputedStyle(document.documentElement);
  const v = (n) => css.getPropertyValue(n).trim();
  const base = { background: v('--term'), foreground: v('--ink'), cursor: v('--accent'), cursorAccent: v('--term'), selectionBackground: v('--select') };
  if (!window.theme.light) return base;
  // Палитра xterm рассчитана на тёмный фон: жёлтый и белый на светлом не видны.
  return { ...base, black: '#1d2423', red: '#a8261c', green: '#1f6b34', yellow: '#7a5800', blue: '#1d55a5', magenta: '#85358a', cyan: '#0f6a70', white: '#5a6462',
    brightBlack: '#6a7472', brightRed: '#c13a2e', brightGreen: '#2b7d42', brightYellow: '#8a6500', brightBlue: '#2f68bb', brightMagenta: '#99469e', brightCyan: '#1c7a80', brightWhite: '#3a4442' };
}

/** Настоящий терминал. Бросает ошибку, если xterm.js не загрузился. */
async function richSink(session, box, signal) {
  await loadXterm();
  if (signal.aborted) return null;
  const term = new window.Terminal({
    fontFamily: getComputedStyle(document.documentElement).getPropertyValue('--mono'), fontSize: 13, scrollback: 5000,
    cursorBlink: false, theme: termTheme(), minimumContrastRatio: 4.5,
    linkHandler: {
      activate(_e, url) {
        if (!/^https?:\/\//i.test(url)) return;
        dialog({ title: 'Открыть ссылку?', body: [h('p', null, 'Ссылку прислала программа в терминале.'), h('pre', { class: 'out' }, clean(url))], ok: 'Открыть', danger: true,
          submit: () => { window.open(url, '_blank', 'noopener,noreferrer'); } });
      },
    },
  });
  const fit = new window.FitAddon.FitAddon();
  term.loadAddon(fit);
  term.open(box);
  let ctrl = false;
  let muted = 0;
  term.onData((d) => {
    if (muted) return;
    if (ctrl && d.length === 1) { d = String.fromCharCode(d.toUpperCase().charCodeAt(0) & 31); sink.setCtrl(false); }
    session.input(d);
  });
  term.onBinary((d) => session.input(Uint8Array.from(d, (c) => c.charCodeAt(0))));
  term.onResize(({ cols, rows }) => session.resize(cols, rows));
  const refit = () => { if (box.clientWidth > 0) fit.fit(); };
  const watch = new ResizeObserver(refit);
  watch.observe(box);
  refit();
  const repaint = () => { term.options.theme = termTheme(); };
  addEventListener('theme', repaint);
  const sink = {
    // На запросы терминалу в старом выводе xterm ответил бы снова, и ответ попал бы в командную строку.
    write(d, replay) { if (replay) muted++; term.write(d, () => { if (replay) muted--; }); },
    reset: () => term.reset(), focus: () => term.focus(),
    keys: true, onctrl: null, setCtrl(v) { ctrl = v; this.onctrl?.(v); }, get ctrl() { return ctrl; },
    dispose() { watch.disconnect(); removeEventListener('theme', repaint); term.dispose(); },
  };
  return sink;
}

/** Запасное поле: вывод без управляющих последовательностей и ввод строками. */
function plainSink(session, box) {
  const text = h('pre', { class: 'out plain', tabindex: 0, 'aria-label': 'Вывод терминала' });
  const line = h('input', { class: 'mono grow', autocomplete: 'off', autocapitalize: 'off', spellcheck: 'false', 'aria-label': 'Строка ввода' });
  box.append(text, h('form', { class: 'row', onsubmit(e) { e.preventDefault(); session.input(`${line.value}\r`); line.value = ''; } }, line, h('button', { type: 'submit' }, 'Ввод')));
  let decoder = new TextDecoder();
  let raw = '';
  let drawn = 0;
  const draw = () => {
    drawn = 0;
    // Незаконченная последовательность в хвосте дождётся следующего куска.
    const cut = raw.search(/\x1b(?:\[[0-?]*[ -/]*|\][^\x07\x1b]*)?$/);
    text.textContent = printable(cut >= 0 ? raw.slice(0, cut) : raw);
    text.scrollTop = text.scrollHeight;
  };
  session.resize(Math.max(40, Math.min(120, Math.floor(box.clientWidth / 8))), 30);
  return {
    write(d) { raw = (raw + decoder.decode(d, { stream: true })).slice(-100000); drawn ||= requestAnimationFrame(draw); },
    reset() { raw = ''; decoder = new TextDecoder(); draw(); }, focus: () => line.focus(), dispose() { cancelAnimationFrame(drawn); },
  };
}

// ---------- Экраны: машины ----------

function machinesView({ signal }) {
  const list = h('ul', { class: 'machines' });
  const filter = h('input', { type: 'search', placeholder: 'Имя, система, группа', 'aria-label': 'Найти машину', oninput: () => draw() });
  const chips = h('div', { class: 'row' });
  let group = '';
  const draw = () => {
    const wait = stateOf('machines', 'Список машин появится, когда сервер его поддержит.');
    if (wait) return void fill(list, h('li', null, wait));
    const groups = [...new Set(S.machines.flatMap((m) => arr(m.groups).map(String)))].sort();
    if (!groups.includes(group)) group = '';
    fill(chips, groups.length > 0 && [
      ['', ...groups].map((g) => h('button', { type: 'button', class: 'chip', 'aria-pressed': String(g === group), onclick: () => { group = g; draw(); } }, g ? clean(g) : 'Все')),
      group && h('a', { class: 'btn', href: `#/group/${encodeURIComponent(group)}` }, 'Команда на группу')]);
    const q = filter.value.trim().toLowerCase();
    const found = S.machines.filter((m) => (!group || arr(m.groups).includes(group))
      && (!q || [m.name, m.hostname, m.os, ...arr(m.groups)].join(' ').toLowerCase().includes(q)))
      .sort((a, b) => Number(b.online) - Number(a.online) || String(a.name).localeCompare(String(b.name), 'ru', { numeric: true }));
    if (!S.machines.length) {
      return void fill(list, h('li', null, note(h('p', null, 'Машин пока нет. Добавьте первую: панель выдаст строку подключения, а на компьютере нужно один раз запустить программу-агент.'),
        h('button', { type: 'button', class: 'primary', onclick: addMachine }, 'Добавить машину'))));
    }
    fill(list, found.length ? found.map(machineRow) : h('li', null, h('p', { class: 'muted' }, 'Ничего не найдено.')));
  };
  on('machines', draw, signal);
  draw();
  return { title: 'Машины', el: [
    h('div', { class: 'bar' }, h('h1', { tabindex: -1 }, 'Машины'), filter, h('button', { type: 'button', class: 'primary', onclick: addMachine }, 'Добавить')), pairingCards(signal), chips, list] };
}

const status = (m) => h('span', { class: m.online ? 'dot on' : 'dot' }, m.needs_update ? 'требует обновления' : m.online ? 'в сети' : ['не в сети', m.last_seen > 0 && `, ${ago(m.last_seen)}`]);

function machineRow(m) {
  const mods = arr(m.modules).filter(isObj);
  return h('li', null, h('a', { class: 'machine', href: `#/m/${m.id}` },
    h('span', { class: 'who' }, bdi(m.name, 'name'), h('span', { class: 'muted' }, bdi(m.hostname), ', ', osName(m))),
    status(m),
    h('span', { class: 'mods muted' }, mods.length ? mods.map((x) => clean(x.name)).join(', ') : 'модулей нет'),
    h('span', { class: 'groups' }, arr(m.groups).map((g) => h('span', { class: 'tag' }, clean(g))))));
}

async function addMachine() {
  const name = h('input', { maxlength: 128, autocomplete: 'off', required: true });
  const r = await dialog({
    title: 'Добавить машину', ok: 'Получить строку',
    body: [field('Как назвать компьютер', name, 'Например: Ноутбук. Имя можно поменять потом.'),
      h('p', { class: 'muted' }, 'Не хотите копировать строку? Возьмите готовый файл: ', h('a', { href: '#/install', onclick(e) { e.currentTarget.closest('dialog').close(); } }, 'Установщик'), '.')],
    async submit() {
      if (!name.value.trim()) throw new Error('Введите имя.');
      return api('POST', '/enroll', { name: name.value.trim() });
    },
  });
  if (!r) return;
  const before = new Set(arr(S.machines).map((m) => m.id));
  const left = h('p', { class: 'muted' });
  const line = h('textarea', { class: 'mono', readonly: true, rows: 4, 'aria-label': 'Строка подключения', value: r.connect, onfocus() { this.select(); } });
  const code = (s) => h('pre', { class: 'out' }, s);
  const done = new AbortController();
  const tick = () => {
    const s = r.expires_at - nowS();
    left.textContent = s > 0 ? `Действует один раз, ещё ${span(s)}. Никому её не показывайте.` : 'Срок строки вышел. Закройте окно и получите новую.';
  };
  const timer = setInterval(() => { tick(); if (!link.live && Math.round(nowS()) % 5 === 0) refresh('machines'); }, 1000);
  tick();
  const state = h('p', { role: 'status' }, 'Ждём подключения…');
  refresh('updates');
  on('machines', () => {
    const m = arr(S.machines).find((x) => !before.has(x.id));
    if (m) fill(state, h('strong', null, 'Подключилась: '), h('a', { href: `#/m/${m.id}`, onclick() { this.closest('dialog').close(); } }, bdi(m.name)));
  }, done.signal);
  await dialog({
    title: 'Строка подключения', ok: null, cancel: 'Закрыть', wide: true,
    onclose() { clearInterval(timer); done.abort(); },
    body: [line, h('div', { class: 'row' }, button('Скопировать', () => copy(r.connect), 'primary')), left, r.warning && h('div', { class: 'note warn' }, h('strong', null, 'Внимание: '), clean(r.warning), '.'), state,
      h('h3', null, 'Windows'),
      agentLinks('windows', done.signal),
      h('ol', null, h('li', null, 'Перенесите на компьютер файл ', h('code', null, 'homectl-agent.exe'), '.'),
        h('li', null, 'Запустите его двойным щелчком и вставьте строку, когда программа о ней спросит.')),
      h('p', { class: 'muted' }, 'Чтобы агент работал и до входа в систему, запустите его от имени администратора.'),
      h('h3', null, 'Linux'),
      agentLinks('linux', done.signal),
      h('p', null, 'Сохраните строку в файл ', h('code', null, 'connect.txt'), ' рядом с программой и выполните:'),
      code('chmod +x homectl-agent\nsudo ./homectl-agent -install --connect-file connect.txt\nrm connect.txt'),
      h('p', { class: 'muted' }, 'Без sudo агент установится только для текущего пользователя.')],
  });
}

function groupView({ signal, params: [group] }) {
  const cmd = h('textarea', { class: 'mono', rows: 3, 'aria-label': 'Команда', spellcheck: 'false', autocapitalize: 'off' });
  const out = h('div', { class: 'stack' });
  const members = () => arr(S.machines).filter((m) => arr(m.groups).includes(group));
  const info = h('p', { class: 'muted' });
  const draw = () => { const m = members(); info.textContent = `${count(m.length, 'машина', 'машины', 'машин')}, в сети ${m.filter((x) => x.online).length}. Те, что не в сети, команду не получат.`; };
  on('machines', draw, signal);
  draw();
  const go = async () => {
    if (!cmd.value.trim()) return cmd.focus();
    const yes = await confirmBox('Выполнить на всей группе?', [h('p', null, `Команда уйдёт на ${count(members().length, 'машину', 'машины', 'машин')} группы «${clean(group)}».`), h('pre', { class: 'out' }, clean(cmd.value))], 'Выполнить');
    if (!yes) return;
    const r = await create({ group, module: 'exec', action: 'run', args: { cmd: cmd.value } });
    const ids = arr(r.tasks);
    fill(out, ids.map((id) => {
      const head = h('h2', null, `Задача ${id}`);
      api('GET', `/tasks/${id}`, null, { signal }).then((t) => fill(head, bdi(machineName(t.machine))), () => {});
      return h('div', null, head, taskView(id, { signal }));
    }));
  };
  return { title: `Группа ${clean(group)}`, el: [h('p', null, h('a', { href: '#/machines' }, 'Машины')), h('h1', { tabindex: -1 }, 'Группа ', bdi(group)), info, cmd,
    h('div', { class: 'row' }, button('Выполнить на группе', go, 'primary')), out] };
}

// ---------- Экран машины ----------

const TABS = [['cmd', 'Команда'], ['term', 'Терминал'], ['files', 'Файлы'], ['ps', 'Процессы'], ['screen', 'Экран'], ['shot', 'Снимок'], ['mods', 'Модули'], ['act', 'Действия'], ['info', 'Сведения']];
// У телефона команд, процессов и установки модулей нет.
const PHONE_TABS = [['phone', 'Телефон'], ['files', 'Файлы'], ['screen', 'Экран'], ['act', 'Действия'], ['info', 'Сведения']];
const tabViews = { phone: phoneTab, cmd: cmdTab, term: termTab, files: filesTab, ps: psTab, screen: screenTab, shot: shotTab, mods: modsTab, act: actTab, info: infoTab };

function machineView(ctx) {
  const id = Number(ctx.params[0]);
  let tab = '';
  const { signal } = ctx;
  const head = h('div', { class: 'mhead' });
  const alert = h('div');
  const body = h('div', { class: 'tab' });
  const nav = h('nav', { class: 'tabs', 'aria-label': 'Разделы машины' });
  let shown = false;
  let last = '';
  const title = h('h1', { tabindex: -1 });
  const draw = () => {
    const m = machine(id);
    if (!m) {
      if (shown && S.machines) return void fill(alert, note('Машина отозвана или удалена. ', h('a', { href: '#/machines' }, 'К списку машин')));
      return void fill(alert, stateOf('machines', '') ?? note('Такой машины нет. ', h('a', { href: '#/machines' }, 'К списку машин')));
    }
    fill(title, bdi(m.name));
    const mark = JSON.stringify([m.online, m.needs_update, m.hostname, m.os, m.online || m.last_seen]);
    if (mark !== last) {
      last = mark;
      fill(head, status(m), h('span', { class: 'muted' }, bdi(m.hostname), ', ', osName(m)));
      fill(alert, isPhone(m) ? m.needs_update ? note('Приложение на телефоне слишком старое для этого сервера. Скачайте новое по ссылке из раздела ', h('a', { href: '#/install' }, '«Установщик»'), ' и поставьте поверх прежнего.') : !m.online && note('Телефон не в сети. Проверьте на нём интернет и откройте приложение Astward Remote.')
        : m.needs_update ? note('Версия агента на этой машине не подходит серверу. Пока он не обновится, команды до неё не дойдут. ', button('Обновить агента', () => updateAgent(m)))
        : !m.online && note('Машина не в сети. ', button('Разбудить', () => wakeUp(m, signal))));
    }
    if (!shown) {
      shown = true;
      const tabs = isPhone(m) ? PHONE_TABS : TABS;
      tab = tabs.some(([k]) => k === ctx.params[1]) ? ctx.params[1] : tabs[0][0];
      fill(nav, tabs.map(([k, t]) => h('a', { href: `#/m/${id}/${k}`, 'aria-current': k === tab ? 'page' : null }, t)));
      requestAnimationFrame(() => nav.querySelector('[aria-current]')?.scrollIntoView({ block: 'nearest', inline: 'center' }));
      fill(body, tabViews[tab]({ ...ctx, id, m }));
    }
  };
  on('machines', draw, signal);
  draw();
  return { title: () => machineName(id), el: [h('div', { class: 'bar tight' }, h('a', { class: 'back', href: '#/machines' }, 'Машины'), title, head), alert, nav, body] };
}

/** Самая новая сборка агента для машины или null, если новее нет. */
function agentFor(m) {
  const best = arr(S.updates).filter((x) => fits(x.target, m)).reduce((a, b) => (!a || newer(String(b.version), String(a.version)) ? b : a), null);
  return best && newer(String(best.version), String(m.agent_version)) ? best : null;
}

async function updateAgent(m) {
  const ok = await confirmBox('Обновить агента?', h('p', null, 'Агент на машине ', h('strong', null, bdi(m.name)), ' скачает новую версию и перезапустится: задачи и терминалы на ней прервутся. Если новая версия не выйдет на связь за две минуты, вернётся прежняя.'), 'Обновить', () => api('POST', `/machines/${m.id}/update`));
  if (ok) toast(`Версия ${clean(ok.version ?? '')} отправлена на машину. Результат появится в сведениях о машине.`);
  if (ok) refresh('machines');
}

const osOf = (target) => ['android', 'windows', 'linux'].find((os) => target.includes(`-${os}`)) ?? '';
const platform = (target) => {
  const os = { android: 'Android', windows: 'Windows', linux: 'Linux' }[osOf(target)] ?? clean(target);
  const arch = { x86_64: '64 бит', aarch64: 'ARM64', i686: '32 бит' }[target.split('-')[0]] ?? clean(target.split('-')[0]);
  return `${os}, ${arch}`;
};

const REFUSED = {
  busy: 'агент уже занят другим обновлением', bad_signature: 'подпись не подошла: сборка и агент из разных выпусков', bad_manifest: 'сборка не подходит этой машине или её описание повреждено',
  not_newer: 'на машине такая же версия или новее', too_soon: 'эта сборка недавно не прижилась, повторить можно через 10 минут после неудачи',
  failed_3_times: 'эта сборка не прижилась три раза, нужна новая версия', download: 'сборка не загрузилась на машину, попробуйте ещё раз',
  replace: 'файл программы занят, например антивирусом, попробуйте позже', not_available: 'агент запущен без установки, такого обновляют вручную',
};

/** Чем закончилось последнее обновление; `u` приходит со слов агента. */
function updateText(u) {
  const version = clean(u.version ?? '');
  const why = u.reason && (Object.hasOwn(REFUSED, u.reason) ? REFUSED[u.reason] : clean(u.reason));
  switch (u.state) {
    case 'offered': return `Обновление до ${version} отправлено, ждём результата. Агент сначала закончит идущие задачи, потом до двух минут проверяет новую версию.`;
    case 'refused': return `Обновление до ${version} отклонено${why ? `: ${why}` : ''}.`;
    case 'failed': return `Версия ${version} не прижилась, машина вернулась к прежней${why ? `: ${why}` : ''}.`;
    case 'done': return `Обновление до ${version} установлено.`;
    default: return `Обновление до ${version}: ${clean(u.state)}${why ? `, ${why}` : ''}.`;
  }
}

/** Кнопки скачивания агента: по одной на платформу, сервер отдаёт самую новую сборку. */
function agentLinks(os, signal) {
  const el = h('div', { class: 'row' });
  const draw = () => {
    if (failed.updates && !S.updates) return void fill(el, h('span', { class: 'muted' }, absent(failed.updates) ? 'Скачать агента отсюда пока нельзя.' : explain(failed.updates)));
    if (!S.updates) return void fill(el, h('span', { class: 'muted' }, 'Ищем программу…'));
    const targets = [...new Set(S.updates.map((x) => x.target))].filter((t) => t.includes(`-${os}`));
    fill(el, targets.length ? targets.map((t) => button(`Скачать агента: ${platform(t)}`, async () => {
      const blob = await (await request('GET', `/agent-updates/${encodeURIComponent(t)}/download`, null, { timeout: 300000 })).blob();
      saveAs(blob, os === 'windows' ? 'homectl-agent.exe' : 'homectl-agent');
    })) : h('span', { class: 'muted' }, 'На сервере нет агента для этой системы. Его загружают в разделе «Модули».'));
  };
  on('updates', draw, signal);
  draw();
  return el;
}

async function wakeUp(m, signal) {
  try {
    await run(m.id, 'core', 'wol', {}, { signal });
    toast('Сигнал отправлен. Компьютер появится в сети через минуту-другую, если включён Wake-on-LAN.');
  } catch (e) {
    if (e.code === 'already_online') refresh('machines');
    throw e;
  }
}

/** null, если модуль на машине есть и включён; иначе объяснение вместо раздела. */
function lacks(m, name) {
  const x = moduleOf(m, name);
  if (x?.disabled) return note(`Модуль ${name} отключён на самой машине. Включить его можно только там, в настройках агента.`);
  if (!x) return note(`Для этого раздела нужен модуль ${name}, на машине его нет. `, h('a', { href: `#/m/${m.id}/mods` }, 'Поставить модуль'));
  return null;
}

/** Раздел оживает сам, когда модуль поставили или включили. */
function needs(ctx, name, build) {
  const el = h('div', { class: 'stack fillh' });
  let built = false;
  const draw = () => {
    if (built) return;
    const why = lacks(machine(ctx.id) ?? ctx.m, name);
    if (why) return void fill(el, why);
    built = true;
    fill(el, build(ctx));
  };
  on('machines', draw, ctx.signal);
  draw();
  return el;
}

const runAs = (value) => select([['user', 'пользователь'], ['system', 'система']], value ?? 'user');

function cmdTab(ctx) {
  return needs(ctx, 'exec', ({ id, m, signal }) => {
    const k = keep(id);
    k.history ??= [];
    let at = k.history.length;
    const out = h('div');
    const cmd = h('textarea', {
      class: 'mono', rows: 2, 'aria-label': 'Команда', spellcheck: 'false', autocapitalize: 'off', autocomplete: 'off', value: k.cmd ?? '',
      placeholder: isWin(m) ? 'ipconfig' : 'uptime',
      oninput() { k.cmd = cmd.value; },
      onkeydown(e) {
        if (e.key === 'Enter' && !e.shiftKey && !e.isComposing) { e.preventDefault(); form.requestSubmit(); }
        const one = !cmd.value.includes('\n');
        if (one && e.key === 'ArrowUp' && at > 0) { e.preventDefault(); cmd.value = k.cmd = k.history[--at]; }
        if (one && e.key === 'ArrowDown' && at < k.history.length) { e.preventDefault(); cmd.value = k.cmd = k.history[++at] ?? ''; }
      },
    });
    const cwd = h('input', { class: 'mono', autocomplete: 'off', value: k.cwd ?? '', oninput() { k.cwd = cwd.value; } });
    const who = runAs();
    const limit = select([[60000, '1 минута'], [600000, '10 минут'], [3600000, '1 час'], [86400000, 'сутки']], 600000);
    const ttl = select([[0, 'не выполнять'], [3600, 'ждать час'], [86400, 'ждать сутки'], [604800, 'ждать неделю']], 0);
    const spawn = check('Запустить и не ждать: программа останется работать, вывода не будет');
    const show = (task) => { k.task = task; fill(out, taskView(task, { signal })); };
    const go = h('button', { type: 'submit', class: 'primary' }, 'Выполнить');
    const form = h('form', {
      class: 'stack',
      async onsubmit(e) {
        e.preventDefault();
        if (!cmd.value.trim() || go.disabled) return;
        go.disabled = true;
        try {
          const args = { cmd: cmd.value };
          if (cwd.value.trim()) args.cwd = cwd.value.trim();
          if (spawn.box.checked) args.detached = true;
          const r = await create({ machine: id, module: 'exec', action: spawn.box.checked ? 'spawn' : 'run', args, run_as: who.value, timeout_ms: Number(limit.value), ttl_s: Number(ttl.value) }, signal);
          if (k.history.at(-1) !== cmd.value) k.history.push(cmd.value);
          at = k.history.length;
          show(r.id);
        } catch (e2) {
          if (e2.name !== 'AbortError') toast(explain(e2), true);
        }
        go.disabled = false;
      },
    }, cmd, h('div', { class: 'row' }, go, h('span', { class: 'muted wide-only' }, 'Enter выполняет, Shift+Enter переносит строку, стрелки листают историю')), h('details', null, h('summary', null, 'Параметры запуска'),
      h('div', { class: 'grid' }, field('Рабочий каталог', cwd), field('От чьего имени', who), field('Прервать через', limit), field('Если машина не в сети', ttl)), spawn.el));
    if (k.task) show(k.task);
    return [form, out];
  });
}

function termTab(ctx) {
  return needs(ctx, 'exec', ({ id, signal }) => {
    const box = h('div', { class: 'term' });
    const info = h('span', { class: 'muted grow', role: 'status' });
    const actions = h('div', { class: 'row' });
    const ctrl = h('button', { type: 'button', 'aria-pressed': 'false', onclick() { sink?.setCtrl(!sink.ctrl); sink?.focus(); } }, 'Ctrl');
    const key = (text, seq, label) => h('button', { type: 'button', 'aria-label': label, onmousedown: (e) => e.preventDefault(), onclick() { session?.input(seq); sink?.focus(); } }, text);
    const keys = h('div', { class: 'keys', hidden: true }, key('Esc', '\x1b'), key('Tab', '\t'), ctrl, key('Ctrl+C', '\x03'), key('←', '\x1b[D', 'Влево'), key('↑', '\x1b[A', 'Вверх'), key('↓', '\x1b[B', 'Вниз'), key('→', '\x1b[C', 'Вправо'));
    let session = terminals.get(id);
    let sink = null;
    let simple = store('localStorage', 'hc.simple') === true;
    const attach = async () => {
      sink?.dispose();
      sink = null;
      fill(box);
      const mine = session;
      let next = null;
      if (!simple) {
        try { next = await richSink(mine, box, signal); } catch {
          simple = true;
          fill(box);
          toast('Полный терминал не загрузился, включён простой режим.', true);
        }
      }
      if (signal.aborted || mine !== session) return void next?.dispose();
      sink = next ?? plainSink(mine, box);
      keys.hidden = !sink.keys;
      sink.onctrl = (v) => ctrl.setAttribute('aria-pressed', String(v));
      for (const part of mine.log) sink.write(part, true);
      mine.sink = sink;
      sink.focus();
    };
    const open = async () => {
      session = new Session(id);
      terminals.set(id, session);
      draw();
      // Размер экрана должен быть известен до запуска оболочки.
      const s = session;
      await attach();
      if (terminals.get(id) === s && !s.closed) s.start();
    };
    const draw = () => {
      info.textContent = session ? session.text || (simple ? 'Простой режим: vim, htop и подобное в нём не работают' : '') : 'Терминал ещё не открыт';
      fill(actions,
        session?.state === 'parked' && button('Подключиться здесь', () => { session.set('start', 'Подключение…'); session.connect(); }),
        session?.active ? button('Закрыть', () => session.close()) : button(session ? 'Открыть новый' : 'Открыть', open, 'primary'),
        session && button(simple ? 'Полный режим' : 'Простой режим', async () => { simple = !simple; store('localStorage', 'hc.simple', simple); await attach(); draw(); }, 'quiet'));
    };
    on('terminal', (mid) => { if (mid === id) draw(); }, signal);
    signal.addEventListener('abort', () => { if (session) session.sink = null; sink?.dispose(); });
    const saved = !session && Number((store('sessionStorage', 'hc.terms') || {})[id]);
    if (saved) {
      // Страницу перезагрузили: сервер держит сессию ещё минуту.
      session = new Session(id);
      session.task = saved;
      terminals.set(id, session);
      const s = session;
      setTimeout(async () => { await attach(); s.connect(); });
    } else if (session) setTimeout(attach);
    draw();
    return [h('div', { class: 'row' }, info, actions), box, keys];
  });
}

// ---------- Файлы ----------

/** `top`: выше этого каталога не подняться. */
function paths(win, top = '/') {
  const sep = win ? '\\' : '/';
  const norm = (p) => {
    p = p.trim();
    if (win) p = p.replace(/\//g, '\\');
    if (win && /^[a-z]:$/i.test(p)) return `${p}\\`;
    while (p.length > 1 && p.endsWith(sep) && !(win && /^[a-z]:\\$/i.test(p))) p = p.slice(0, -1);
    return p;
  };
  const join = (dir, name) => (dir.endsWith(sep) ? dir + name : dir + sep + name);
  const up = (p) => {
    if (win ? /^[a-z]:\\$/i.test(p) || /^\\\\[^\\]+\\[^\\]+$/.test(p) : p === top || p === '/') return null;
    const i = p.lastIndexOf(sep);
    if (i < 0) return null;
    return norm(p.slice(0, i) || sep) + (win && /^[a-z]:$/i.test(p.slice(0, i)) && !norm(p.slice(0, i)).endsWith(sep) ? sep : '');
  };
  return { sep, norm, join, up };
}

const RESERVED = /^(con|prn|aux|nul|com\d|lpt\d)(\..*)?$/i;
function badName(name, win) {
  if (!name.trim()) return 'Введите имя.';
  if (name === '.' || name === '..' || /[/\u0000]/.test(name)) return 'В имени не может быть косой черты.';
  if (win && (/[\\:*?"<>|]/.test(name) || RESERVED.test(name) || /[. ]$/.test(name))) return 'Windows не допускает такое имя.';
  return null;
}

function filesTab(ctx) {
  return needs(ctx, 'files', ({ id, m, signal }) => {
    const win = isWin(m);
    // Дальше общей памяти приложение на телефоне не пускает.
    const top = isPhone(m) ? '/storage/emulated/0' : '/';
    const P = paths(win, top);
    const k = keep(id);
    const user = typeof m.meta?.user === 'string' && !/[\\/:]/.test(m.meta.user) ? m.meta.user : '';
    const home = user && (win ? `C:\\Users\\${user}` : user === 'root' ? '/root' : `/home/${user}`);
    let dir = k.dir ?? store('localStorage', `hc.dir.${id}`) ?? (win ? 'C:\\' : top);
    let entries = [];
    let more = false;
    let limit = 300;
    let turn = 0;

    const path = h('input', { class: 'mono grow', 'aria-label': 'Каталог', spellcheck: 'false', autocapitalize: 'off', autocomplete: 'off' });
    const filter = h('input', { type: 'search', class: 'grow', placeholder: 'Найти в каталоге', 'aria-label': 'Найти в каталоге', oninput: () => { limit = 300; draw(); } });
    const list = h('ul', { class: 'files' });
    const foot = h('div', { class: 'row' });
    const msg = h('div', { role: 'status' });
    const ups = h('ul', { class: 'list uploads' });
    const upBtn = button('Вверх', () => { const p = P.up(dir); if (p) return open(p); });

    const load = async (target, after) => {
      const mine = ++turn;
      fill(msg, h('p', { class: 'muted' }, 'Читаем каталог…'));
      try {
        const args = { path: target };
        if (after) args.after = after;
        const t = await run(id, 'files', 'list', args, { signal });
        if (mine !== turn) return;
        const got = arr(t.result?.entries).filter((e) => isObj(e) && typeof e.name === 'string');
        entries = after ? entries.concat(got) : got;
        more = t.result?.truncated === true && got.length > 0;
        dir = k.dir = target;
        store('localStorage', `hc.dir.${id}`, dir);
        path.value = dir;
        upBtn.disabled = !P.up(dir);
        fill(msg);
        draw();
      } catch (e) {
        if (e.name === 'AbortError' || mine !== turn) return;
        // Остаёмся в прежнем каталоге: набранный путь не теряется.
        fill(msg, h('p', { class: 'error' }, explain(e)), ' ', button('Повторить', () => load(target, after)));
      }
    };
    const open = (target) => { limit = 300; filter.value = ''; path.value = target; return load(target); };
    const reload = () => load(dir);

    const rank = (e) => (e.type === 'dir' ? 0 : 1);
    const draw = () => {
      const q = filter.value.trim().toLowerCase();
      const found = entries.filter((e) => !q || e.name.toLowerCase().includes(q)).sort((a, b) => rank(a) - rank(b) || a.name.localeCompare(b.name, 'ru', { numeric: true }));
      fill(list, found.slice(0, limit).map(row));
      if (!found.length) fill(list, h('li', null, h('p', { class: 'muted' }, q ? 'Ничего не найдено.' : 'Каталог пуст.')));
      fill(foot, h('span', { class: 'muted' }, more ? `Прочитано ${entries.length}, в каталоге есть ещё` : `Всего ${entries.length}`),
        found.length > limit && button('Показать больше', () => { limit += 1000; draw(); }),
        more && button('Прочитать дальше', () => load(dir, entries.reduce((a, e) => (cmp(e.name, a) > 0 ? e.name : a), ''))));
    };
    const row = (e) => {
      const full = P.join(dir, e.name);
      const isDir = e.type === 'dir';
      const kind = { dir: 'каталог', symlink: 'ссылка', other: 'особый' }[e.type];
      return h('li', null,
        h('button', { type: 'button', class: isDir ? 'entry dir' : 'entry', onclick: () => (isDir ? open(full) : actions(e, full)) }, bdi(e.name), isDir && h('span', { class: 'sr' }, ', каталог')),
        h('span', { class: 'muted num' }, isDir ? '' : kind ?? bytes(e.size)), h('span', { class: 'muted date' }, timeEl(e.modified)),
        h('button', { type: 'button', class: 'quiet', 'aria-label': `Действия: ${clean(e.name)}`, onclick: () => actions(e, full) }, 'Ещё'));
    };

    const download = async (e, full) => {
      toast('Машина передаёт файл на сервер, потом начнётся скачивание.');
      const t = await run(id, 'files', 'read', { path: full }, { signal, timeout_ms: 3600000 });
      const a = arr(t.artifacts)[0];
      if (!a) throw new Error('Модуль не вернул файл.');
      save(t.id, a.name);
    };
    const actions = (e, full) => {
      const isDir = e.type === 'dir';
      const close = (fn) => async function click() { this.closest('dialog').close(); try { await fn(); } catch (x) { if (x.name !== 'AbortError') toast(explain(x), true); } };
      dialog({
        title: bdi(e.name), ok: null, cancel: 'Закрыть',
        body: [h('p', { class: 'muted wrap' }, clean(full)), h('p', { class: 'muted' }, [isDir ? 'Каталог' : bytes(e.size), e.modified && when(e.modified)].filter(Boolean).join(', ')),
          h('div', { class: 'stack' }, isDir ? h('button', { type: 'button', onclick: close(() => open(full)) }, 'Открыть') : h('button', { type: 'button', class: 'primary', onclick: close(() => download(e, full)) }, 'Скачать'),
            h('button', { type: 'button', onclick: close(() => rename(e, full)) }, 'Переименовать или переместить'),
            h('button', { type: 'button', onclick: close(() => copy(full)) }, 'Скопировать путь'),
            h('button', { type: 'button', class: 'danger', onclick: close(() => remove(e, full)) }, 'Удалить'))],
      });
    };
    const rename = async (e, full) => {
      const to = h('input', { class: 'mono', value: full, spellcheck: 'false', autocomplete: 'off' });
      const over = check('Заменить, если такой файл уже есть');
      const ok = await dialog({ title: 'Переименовать или переместить', body: [field('Новый полный путь', to), over.el], ok: 'Переименовать',
        async submit() {
          const p = P.norm(to.value);
          const wrong = badName(p.slice(p.lastIndexOf(P.sep) + 1), win);
          if (wrong) throw new Error(wrong);
          if (p === full) throw new Error('Путь не изменился.');
          await run(id, 'files', 'rename', { path: full, to: p, overwrite: over.box.checked }, { signal });
        } });
      if (ok) await reload();
    };
    const remove = async (e, full) => {
      const isDir = e.type === 'dir';
      const all = check('Вместе со всем содержимым');
      const ok = await confirmBox(isDir ? 'Удалить каталог?' : 'Удалить файл?', [h('pre', { class: 'out' }, clean(full)), isDir && all.el, h('p', null, 'Удаление мимо корзины, вернуть будет нельзя.')], 'Удалить',
        () => run(id, 'files', 'delete', { path: full, recursive: isDir && all.box.checked }, { signal, timeout_ms: 600000 }));
      if (ok) await reload();
    };
    const mkdir = async () => {
      const name = h('input', { autocomplete: 'off' });
      const ok = await dialog({ title: 'Новый каталог', body: field('Имя', name, `Появится в ${clean(dir)}`), ok: 'Создать',
        async submit() {
          const wrong = badName(name.value, win);
          if (wrong) throw new Error(wrong);
          await run(id, 'files', 'mkdir', { path: P.join(dir, name.value) }, { signal });
        } });
      if (ok) await reload();
    };
    const sendFiles = async (files) => {
      const into = dir;
      for (const file of files) {
        const wrong = badName(file.name, win);
        if (wrong) { toast(`${clean(file.name)}: ${wrong}`, true); continue; }
        const same = entries.find((e) => (win ? e.name.toLowerCase() === file.name.toLowerCase() : e.name === file.name));
        if (same?.type === 'dir') { toast(`${clean(file.name)}: здесь уже есть каталог с таким именем.`, true); continue; }
        if (same && !(await confirmBox('Заменить файл?', h('p', null, bdi(file.name), ' уже есть в этом каталоге. Прежнее содержимое пропадёт.'), 'Заменить'))) continue;
        const full = P.join(into, file.name);
        upload({ machine: id, args: { path: full, overwrite: Boolean(same) }, label: full, file });
      }
    };
    const picker = h('input', { type: 'file', multiple: true, class: 'sr', tabindex: -1, 'aria-hidden': 'true', onchange() { sendFiles([...picker.files]); picker.value = ''; } });

    const drawUps = () => {
      const mine = uploads.filter((u) => u.machine === id);
      const old = pending().filter((p) => p.machine === id && !uploads.some((u) => u.task === p.task));
      fill(ups, mine.map(uploadRow), old.map((p) => h('li', null, h('div', { class: 'row' }, h('span', { class: 'grow wrap' }, 'Загрузка не закончена: ', bdi(p.path)),
        button('Продолжить', async () => { await open(P.up(p.path) ?? dir); toast(`Выберите тот же файл: ${clean(p.name)}`); picker.click(); }),
        button('Забыть', () => { store('localStorage', PENDING, pending().filter((x) => x.task !== p.task)); drawUps(); api('DELETE', `/tasks/${p.task}`).catch(() => {}); }, 'quiet')))));
    };
    on('uploads', drawUps, signal);
    on('uploaded', (u) => { if (u.machine === id && P.up(u.path) === dir) reload(); }, signal);

    const el = h('div', { class: 'stack drop',
      ondragover(e) { if (e.dataTransfer?.types.includes('Files')) { e.preventDefault(); el.classList.add('over'); } },
      ondragleave(e) { if (!el.contains(e.relatedTarget)) el.classList.remove('over'); },
      ondrop(e) { e.preventDefault(); el.classList.remove('over'); sendFiles([...e.dataTransfer.files]); } },
    h('form', { class: 'row', onsubmit(e) { e.preventDefault(); open(P.norm(path.value)); } }, upBtn, path, h('button', { type: 'submit' }, 'Перейти')),
    h('div', { class: 'row' }, home && button('Домашний', () => open(home)), button(win ? 'Диск C:' : isPhone(m) ? 'Память телефона' : 'Корень', () => open(win ? 'C:\\' : top)), button('Обновить', reload), button('Новый каталог', mkdir),
      button('Загрузить файлы', () => picker.click(), 'primary'), filter), picker, ups, msg, list, foot);
    drawUps();
    path.value = dir;
    load(dir);
    return el;
  });
}

/** Порядок байтов UTF-8, как у модуля: от него зависит продолжение списка. */
function cmp(a, b) {
  const x = [...a];
  const y = [...b];
  for (let i = 0; i < Math.min(x.length, y.length); i++) {
    const d = x[i].codePointAt(0) - y[i].codePointAt(0);
    if (d) return d;
  }
  return x.length - y.length;
}

// ---------- Процессы, экран ----------

function psTab(ctx) {
  return needs(ctx, 'processes', ({ id, m, signal }) => {
    let rows = [];
    let limit = 200;
    let cut = false;
    const k = keep(id);
    const filter = h('input', { type: 'search', class: 'grow', placeholder: 'Имя, PID или пользователь', 'aria-label': 'Найти процесс', oninput: () => { limit = 200; draw(); } });
    const order = select([['memory', 'по памяти'], ['cpu_ms', 'по времени процессора'], ['name', 'по имени'], ['started', 'сначала новые']], k.order ?? 'memory', { 'aria-label': 'Порядок', onchange() { k.order = order.value; draw(); } });
    const body = h('tbody');
    const msg = h('div', { role: 'status' });
    const foot = h('div', { class: 'row' });
    const load = async () => {
      fill(msg, h('p', { class: 'muted' }, 'Читаем список…'));
      try {
        const t = await run(id, 'processes', 'list', {}, { signal });
        rows = arr(t.result?.processes).filter((p) => isObj(p) && Number.isInteger(p.pid));
        cut = t.result?.truncated === true;
        fill(msg);
        draw();
      } catch (e) {
        if (e.name !== 'AbortError') fill(msg, h('p', { class: 'error' }, explain(e)));
      }
    };
    const draw = () => {
      const q = filter.value.trim().toLowerCase();
      const by = order.value;
      const found = rows.filter((p) => !q || String(p.name).toLowerCase().includes(q) || String(p.pid) === q || String(p.user ?? '').toLowerCase().includes(q))
        .sort((a, b) => (by === 'name' ? String(a.name).localeCompare(String(b.name)) : (b[by] || 0) - (a[by] || 0)));
      fill(body, found.slice(0, limit).map((p) => h('tr', null, h('td', { class: 'wrap' }, bdi(p.name)), h('td', { class: 'num', 'data-l': 'PID' }, p.pid), h('td', { class: 'num' }, bytes(p.memory)),
        h('td', { class: 'num wide-only' }, span((p.cpu_ms || 0) / 1000)), h('td', { class: 'wide-only wrap' }, clean(p.user ?? '')), h('td', null, h('button', { type: 'button', class: 'quiet danger', 'aria-label': `Завершить ${clean(p.name)}, PID ${p.pid}`, onclick: () => kill(p) }, 'Завершить')))));
      fill(foot, h('span', { class: 'muted' }, `Показано ${Math.min(limit, found.length)} из ${rows.length}${cut ? ', список неполный' : ''}`), found.length > limit && button('Показать больше', () => { limit += 500; draw(); }));
    };
    const kill = async (p, force = false) => {
      let t;
      const ok = await confirmBox(force ? 'Завершить принудительно?' : 'Завершить процесс?', [h('p', null, bdi(p.name), `, PID ${p.pid}`, p.user ? [', ', clean(p.user)] : ''), h('p', null, 'Несохранённые данные программы пропадут.')], 'Завершить',
        async () => { t = await run(id, 'processes', 'kill', { pid: p.pid, ...(Number.isInteger(p.started) && { started: p.started }), ...(force && { force }) }, { signal }); });
      if (!ok) return;
      if (t.result?.exited === false && !force && !isWin(m)) { toast('Процесс не завершился сам.'); return kill(p, true); }
      toast(t.result?.exited === false ? 'Процесс ещё не завершился.' : 'Процесс завершён.');
      load();
    };
    load();
    return [h('div', { class: 'row' }, filter, order, button('Обновить', load)), msg,
      h('table', { class: 'ps' }, h('thead', null, h('tr', null, h('th', null, 'Имя'), h('th', { class: 'num' }, 'PID'), h('th', { class: 'num' }, 'Память'), h('th', { class: 'num wide-only' }, 'Время ЦП'), h('th', { class: 'wide-only' }, 'Пользователь'), h('th', null, h('span', { class: 'sr' }, 'Действие')))), body), foot];
  });
}

// ---------- Телефон ----------

/** Что включают на самом телефоне, в приложении, под теми же названиями. */
const ALLOWED = { files: 'Файлы', screen: 'Экран и нажатия', notifications: 'Уведомления', location: 'Место на карте' };
const NETWORKS = { wifi: 'Wi-Fi', cell: 'мобильная', ethernet: 'кабель', none: 'нет' };

function phoneTab(ctx) {
  return needs(ctx, 'phone', ({ id, signal }) => {
    const act = async (action, args = {}, done = '') => {
      const t = await run(id, 'phone', action, args, { signal });
      if (done) toast(done);
      return t.result ?? {};
    };
    const has = (action) => arr(manifestOf(moduleOf(machine(id), 'phone') ?? {}, id)?.actions).some((a) => a.name === action);
    const facts = h('dl', { class: 'facts' });
    const missing = h('div');
    const msg = h('div', { role: 'status' });
    const load = async () => {
      let r;
      try { r = await act('status'); fill(msg); } catch (e) {
        if (e.name !== 'AbortError') fill(msg, h('p', { class: 'error' }, explain(e)));
        return;
      }
      const row = (k, v) => v && [h('dt', null, k), h('dd', null, v)];
      fill(facts, row('Заряд', Number.isFinite(r.battery) && `${r.battery} %${r.charging ? ', заряжается' : ''}${Number.isFinite(r.temperature) ? `, ${r.temperature} °C` : ''}`),
        row('Сеть', r.network && (Object.hasOwn(NETWORKS, r.network) ? NETWORKS[r.network] : clean(r.network))),
        row('Экран', typeof r.screen_on === 'boolean' && `${r.screen_on ? 'включён' : 'погашен'}${r.locked ? ', заблокирован' : ''}`),
        row('Память', r.storage_total > 0 && `свободно ${bytes(r.storage_free)} из ${bytes(r.storage_total)}`),
        row('Модель', r.model && clean(r.model)), row('Android', r.android && clean(r.android)));
      const off = isObj(r.allowed) ? Object.keys(ALLOWED).filter((k) => r.allowed[k] === false).map((k) => `«${ALLOWED[k]}»`) : [];
      fill(missing, off.length > 0 && note(`На телефоне не включено: ${off.join(', ')}. Откройте на нём Astward Remote, там карточка «Что можно из панели».`));
    };
    load();
    const top = [h('div', { class: 'row' }, h('h2', { class: 'grow' }, 'Состояние'), button('Обновить', load)), msg, facts, missing];
    if (!has('ring')) return [top, note('Управлять этим телефоном пока нельзя: на нём старое приложение. Скачайте новое по ссылке из раздела ', h('a', { href: '#/install' }, '«Установщик»'), ' и поставьте поверх, подключать заново не нужно.')];

    const place = h('div', { role: 'status' });
    const locate = async () => {
      fill(place, h('p', { class: 'muted' }, 'Ищем, это до полуминуты…'));
      try {
        const r = await act('locate');
        const [lat, lon] = [Number(r.latitude), Number(r.longitude)];
        if (!Number.isFinite(lat) || !Number.isFinite(lon)) throw new Error('Телефон не сообщил место.');
        const near = `${lat.toFixed(5)}, ${lon.toFixed(5)}`;
        fill(place, h('p', null, h('a', { href: `https://www.openstreetmap.org/?mlat=${lat}&mlon=${lon}#map=17/${lat}/${lon}`, target: '_blank', rel: 'noopener noreferrer' }, `Открыть на карте: ${near}`),
          h('span', { class: 'muted' }, `, точность ${Number(r.accuracy_m)} м${r.age_s > 120 ? `, было ${span(r.age_s)} назад` : ''}`)));
      } catch (e) { fill(place); throw e; }
    };

    const text = h('textarea', { rows: 2, maxlength: 4000, autocomplete: 'off' });
    const written = () => { if (!text.value.trim()) { text.focus(); throw new Error('Напишите текст.'); } return text.value; };
    const link = () => { const url = written().trim(); return act('link', { url: /^https?:/i.test(url) ? url : `https://${url}` }, 'Открыто на телефоне'); };

    const stream = select([['media', 'Музыка и видео'], ['ring', 'Звонок'], ['notification', 'Уведомления'], ['alarm', 'Будильник']], 'media');
    const level = select([0, 10, 25, 50, 75, 100].map((n) => [n, `${n} %`]), 50);

    const apps = h('div', { class: 'stack' });
    const showApps = async () => {
      const r = await act('apps');
      const all = arr(r.apps).filter((a) => isObj(a) && typeof a.package === 'string');
      const list = h('ul', { class: 'list' });
      const find = h('input', { type: 'search', placeholder: 'Найти программу', 'aria-label': 'Найти программу', oninput: () => draw() });
      const draw = () => {
        const q = find.value.trim().toLowerCase();
        const found = all.filter((a) => `${a.name}\n${a.package}`.toLowerCase().includes(q));
        fill(list, found.length ? found.map((a) => h('li', null, h('div', { class: 'row' }, h('span', { class: 'grow' }, bdi(a.name)), button('Открыть', () => act('open', { package: a.package }, 'Открыто на телефоне')))))
          : h('li', null, h('p', { class: 'muted' }, 'Ничего не найдено.')));
      };
      draw();
      fill(apps, find, r.cut && h('p', { class: 'muted' }, 'Показаны не все: программ слишком много.'), list);
    };

    const notices = h('ul', { class: 'list' });
    const showNotices = async () => {
      const r = await act('notifications');
      const all = arr(r.notifications).filter(isObj);
      fill(notices, all.length ? all.map((n) => {
        const li = h('li', null, h('div', { class: 'row' }, h('strong', { class: 'grow' }, bdi(n.app)), h('span', { class: 'muted' }, timeEl(n.at)),
          n.clearable && button('Убрать', async () => { await act('dismiss', { key: n.key }); li.remove(); }, 'quiet')),
        n.title && h('p', { class: 'wrap' }, bdi(n.title)), n.text && h('p', { class: 'muted wrap' }, bdi(n.text)));
        return li;
      }) : h('li', null, h('p', { class: 'muted' }, 'Уведомлений нет.')), r.cut && h('li', null, h('p', { class: 'muted' }, 'Показаны не все.')));
    };

    return [top,
      h('h2', null, 'Найти'), h('div', { class: 'row' }, button('Позвонить громко', () => act('ring', {}, 'Телефон звонит 30 секунд'), 'primary'), button('Замолчать', () => act('quiet', {}, 'Звонок прекращён')), button('Где телефон', locate)), place,
      h('h2', null, 'Быстрые кнопки'), h('div', { class: 'row' }, button('Фонарик вкл.', () => act('torch', { on: true })), button('Фонарик выкл.', () => act('torch', { on: false })),
        button('Предыдущая', () => act('media', { key: 'previous' })), button('Играть или пауза', () => act('media', { key: 'toggle' })), button('Следующая', () => act('media', { key: 'next' }))),
      h('div', { class: 'row low' }, field('Громкость', stream), field('Уровень', level), button('Поставить', () => act('volume', { stream: stream.value, percent: Number(level.value) }, 'Громкость изменена'))),
      h('h2', null, 'Отправить на телефон'), field('Текст или ссылка', text), h('div', { class: 'row' }, button('Показать сообщением', () => act('message', { text: written() }, 'Сообщение на телефоне')), button('В буфер обмена', () => act('clipboard', { text: written() }, 'Можно вставлять на телефоне')), button('Открыть ссылку', link)),
      h('div', { class: 'row' }, h('h2', { class: 'grow' }, 'Уведомления'), button('Прочитать', showNotices)), notices,
      h('div', { class: 'row' }, h('h2', { class: 'grow' }, 'Программы'), button('Показать', showApps)), apps];
  });
}

// ---------- Экран ----------

function screenTab(ctx) {
  if (!isWin(ctx.m) && !isPhone(ctx.m)) return note('Смотреть экран и управлять им можно у машин с Windows и у телефонов.');
  return needs(ctx, 'screen', ({ id, signal }) => {
    const el = h('div', { class: 'stack' }, h('p', { class: 'muted' }, 'Загрузка…'));
    const load = async () => {
      let mod;
      try { mod = await import('/assets/screen.js'); } catch {
        // Неудачную загрузку модуля браузер запоминает: помогает только новая страница.
        return void fill(el, note('Не удалось загрузить управление экраном. ', button('Обновить страницу', () => location.reload())));
      }
      if (signal.aborted) return;
      const m = { id, name: machineName(id), online: machine(id)?.online === true, phone: isPhone(ctx.m) };
      fill(el, mod.screenView({ machine: m, api, create, wsUrl, h, button, toast, explain, reason: (t) => new TaskFailed(t).message, signal }).el);
    };
    load();
    return el;
  });
}

function shotTab(ctx) {
  return needs(ctx, 'screenshot', ({ id, m, signal }) => {
    const k = keep(id);
    const display = select([['', 'основной']], '', { onchange() { k.display = display.value; } });
    const format = select([['', 'PNG, без потерь'], ['jpeg', 'JPEG, меньше размер']], k.format ?? '', { onchange() { k.format = format.value; } });
    const hint = h('span', { class: 'muted' });
    const options = () => {
      const all = arr(k.displays).filter((d) => isObj(d) && Number.isInteger(d.display));
      fill(display, h('option', { value: '' }, 'основной'), all.length > 1 && [all.map((d) => h('option', { value: d.display }, `${d.display}: ${Number(d.width)}×${Number(d.height)}${d.primary ? ', основной' : ''}${d.name ? `, ${clip(clean(d.name), 40)}` : ''}`)), h('option', { value: 0 }, 'все сразу')]);
      display.value = k.display ?? '';
      if (display.selectedIndex < 0) display.value = k.display = '';
    };
    const look = async () => {
      try {
        const t = await run(id, 'screenshot', 'list', {}, { signal });
        k.displays = arr(t.result?.displays);
        hint.textContent = '';
        options();
      } catch (e) {
        if (e.name !== 'AbortError') hint.textContent = `Список мониторов не получен. ${explain(e)}`;
      }
    };
    options();
    if (m.online) look();
    const view = h('div', { class: 'stack' });
    let url = null;
    signal.addEventListener('abort', () => url && URL.revokeObjectURL(url));
    const show = async (task, name, at) => {
      const next = await pictureUrl(task, name, signal);
      if (url) URL.revokeObjectURL(url);
      url = next;
      fill(view, h('div', { class: 'row' }, h('span', { class: 'muted grow' }, 'Снято ', timeEl(at)), button('Скачать', () => save(task, name))),
        h('a', { href: url, target: '_blank', rel: 'noopener' }, h('img', { src: url, class: 'shot', alt: `Снимок экрана: ${machineName(id)}` })));
    };
    const take = async () => {
      const args = {};
      if (display.value) args.display = Number(display.value);
      if (format.value) args.format = format.value;
      const t = await run(id, 'screenshot', 'capture', args, { signal });
      const a = arr(t.artifacts)[0];
      if (!a) throw new Error('Модуль не вернул картинку.');
      k.shot = [t.id, a.name, t.created_at];
      await show(...k.shot);
    };
    if (k.shot) show(...k.shot).catch(() => {});
    return [h('div', { class: 'row low' }, field('Монитор', display), field('Формат', format), button('Сделать снимок', take, 'primary')), hint,
      !m.user_session && m.online && note('На машине никто не вошёл в систему, снимок может не получиться.'), view];
  });
}

// ---------- Модули и действия ----------

function newer(a, b) {
  const x = a.split(/[.+-]/).map(Number);
  const y = b.split(/[.+-]/).map(Number);
  for (let i = 0; i < 3; i++) if ((x[i] || 0) !== (y[i] || 0)) return (x[i] || 0) > (y[i] || 0);
  return false;
}

function modsTab({ id, signal }) {
  const has = h('ul', { class: 'list' });
  const can = h('div');
  const draw = () => {
    const m = machine(id);
    if (!m) return;
    const mine = arr(m.modules).filter((x) => isObj(x) && typeof x.name === 'string');
    const offers = arr(S.modules).filter((x) => x.uploaded && fits(x.target, m));
    const best = (name) => offers.filter((x) => x.name === name).reduce((a, b) => (!a || newer(b.version, a.version) ? b : a), null);
    fill(has, mine.length ? mine.map((x) => {
      const man = manifestOf(x, id);
      const next = best(x.name);
      return h('li', null, h('div', { class: 'row' }, h('span', { class: 'grow' }, named(man?.title, x.name), ' ', h('span', { class: 'muted' }, clean(x.version))),
        x.disabled && h('span', { class: 'badge off' }, 'отключён на машине'), x.signed === false && h('span', { class: 'badge bad' }, 'без подписи'),
        next && newer(next.version, String(x.version)) && button(`Обновить до ${clean(next.version)}`, () => install(next)),
        button('Убрать', () => remove(x), 'quiet danger')));
    }) : h('li', null, h('p', { class: 'muted' }, 'Модулей на машине нет.')));
    const wait = stateOf('modules', 'Список модулей на сервере появится позже.');
    if (wait) return void fill(can, wait);
    const free = [...new Set(offers.map((x) => x.name))].filter((n) => !mine.some((x) => x.name === n)).map(best);
    fill(can, free.length ? h('ul', { class: 'list' }, free.map((x) => h('li', null, h('div', { class: 'row' }, h('span', { class: 'grow' }, named(x.title, x.name), ' ', h('span', { class: 'muted' }, clean(x.version), ', ', bytes(x.size))),
      !x.signed && h('span', { class: 'badge bad' }, 'без подписи'), button('Поставить', () => install(x), 'primary')))))
      : h('p', { class: 'muted' }, 'Других модулей для этой системы на сервере нет. ', h('a', { href: '#/packages' }, 'Загрузить на сервер')));
  };
  const install = async (x) => {
    if (!x.signed && !(await confirmBox('Поставить модуль без подписи?', h('p', null, 'Никто не подтвердил, откуда он. Машина примет его, только если это разрешено в её собственных настройках.'), 'Поставить'))) return;
    await settle(await api('POST', `/machines/${id}/modules`, { name: x.name, version: x.version }));
    toast('Модуль поставлен');
    refresh('machines');
  };
  const remove = async (x) => {
    const ok = await confirmBox('Убрать модуль с машины?', h('p', null, h('code', null, clean(x.name)), ': связанные с ним разделы перестанут работать. Поставить его можно снова.'), 'Убрать', async () => { await settle(await api('DELETE', `/machines/${id}/modules/${encodeURIComponent(x.name)}`)); });
    if (ok) { toast('Модуль убран'); refresh('machines'); }
  };
  on('machines', draw, signal);
  on('modules', draw, signal);
  refresh('modules');
  draw();
  return [h('h2', null, 'На машине'), has, h('h2', null, 'Можно поставить'), can];
}

/** Поля по описанию из манифеста. `read` возвращает args или бросает понятную ошибку. */
function argsForm(specs, initial = {}) {
  const rows = specs.map((a) => {
    const label = [a.title ? clean(a.title) : clean(a.name), a.required && h('span', { class: 'muted' }, ' (обязательно)')];
    const old = Object.hasOwn(initial, a.name) ? initial[a.name] : undefined;
    const name = clean(a.title || a.name);
    if (a.type === 'bool') {
      const s = select([['', 'не задано'], ['true', 'да'], ['false', 'нет']], old === undefined ? '' : String(old));
      return { a, el: field(label, s), get: () => (s.value ? s.value === 'true' : undefined), bad: () => s.focus() };
    }
    if (a.type === 'int') {
      const i = h('input', { inputmode: 'numeric', autocomplete: 'off', value: old === undefined ? '' : String(old) });
      return { a, el: field(label, i), bad: () => i.focus(), get() {
        const v = i.value.trim();
        if (!v) return undefined;
        if (!/^-?\d+$/.test(v) || !Number.isSafeInteger(Number(v))) { i.focus(); throw new Error(`${name}: нужно целое число.`); }
        return Number(v);
      } };
    }
    if (a.type === 'string_map') {
      const box = h('div', { class: 'stack' });
      const pair = (k = '', v = '') => {
        const line = h('div', { class: 'row pair' }, h('input', { 'aria-label': 'Имя', placeholder: 'имя', value: k, autocomplete: 'off' }), h('input', { 'aria-label': 'Значение', placeholder: 'значение', value: v, autocomplete: 'off' }), h('button', { type: 'button', class: 'quiet', onclick: () => line.remove() }, 'Убрать'));
        box.append(line);
      };
      for (const [k, v] of Object.entries(isObj(old) ? old : {})) pair(k, String(v));
      return { a, bad() {}, el: h('fieldset', { class: 'field' }, h('legend', null, label), box, h('button', { type: 'button', onclick: () => pair() }, 'Добавить строку')), get() {
        const out = Object.create(null);
        for (const line of box.children) {
          const [k, v] = line.querySelectorAll('input');
          if (k.value) out[k.value] = v.value;
          else if (v.value) { k.focus(); throw new Error(`${name}: у значения нет имени.`); }
        }
        return Object.keys(out).length ? out : undefined;
      } };
    }
    if (a.type === 'string') {
      const t = h('textarea', { rows: 1, class: 'mono', spellcheck: 'false', autocapitalize: 'off', value: old === undefined ? '' : String(old) });
      return { a, el: field(label, t), get: () => (t.value === '' ? undefined : t.value), bad: () => t.focus() };
    }
    const t = h('textarea', { rows: 1, class: 'mono', value: old === undefined ? '' : JSON.stringify(old) });
    return { a, el: field(label, t, `Тип ${clean(a.type)} панели незнаком, введите JSON.`), bad: () => t.focus(), get() {
      if (!t.value.trim()) return undefined;
      try { return JSON.parse(t.value); } catch { t.focus(); throw new Error(`${name}: это не JSON.`); }
    } };
  });
  return {
    el: rows.length ? h('div', { class: 'stack' }, rows.map((r) => r.el)) : h('p', { class: 'muted' }, 'Параметров нет.'),
    read() {
      const out = Object.create(null);
      for (const r of rows) {
        const v = r.get();
        if (v !== undefined) out[r.a.name] = v;
        else if (r.a.required) { r.bad(); throw new Error(`Заполните поле «${clean(r.a.title || r.a.name)}».`); }
      }
      return out;
    },
  };
}

/** Этот модуль подключает нейросети, запускает его только кнопка в «Ассистенте». */
const CONNECTS = 'assistant';

function actTab({ id, signal }) {
  const el = h('div', { class: 'stack' });
  let sig = null;
  const draw = () => {
    const m = machine(id);
    const wait = stateOf('modules', 'Действия модулей появятся здесь, когда сервер научится отдавать их описания.');
    if (wait) { sig = null; return void fill(el, wait); }
    if (!m) return;
    const mods = arr(m.modules).filter((x) => isObj(x) && !x.disabled && x.name !== CONNECTS).map((x) => [x, manifestOf(x, id)]);
    // Заполненную форму не пересобираем, пока описания те же.
    const mark = JSON.stringify(mods.map(([x, man]) => [x.name, x.signed, man]));
    if (mark === sig) return;
    sig = mark;
    fill(el, mods.length ? mods.map(([x, man]) => h('section', null, h('h2', null, named(man?.title, x.name)),
      man ? man.actions.map((a) => actionForm(m, x, a, signal)) : h('p', { class: 'muted' }, 'Сервер пока не получил описание этой версии модуля.')))
      : note('На машине нет включённых модулей.'));
  };
  on('machines', draw, signal);
  on('modules', draw, signal);
  if (!S.modules) refresh('modules');
  draw();
  return el;
}

function actionForm(m, mod, a, signal) {
  const danger = a.dangerous || mod.signed === false;
  const title = named(a.title, a.name);
  const head = h('summary', null, title, danger && h('span', { class: 'badge wait' }, 'опасное'));
  if (a.interactive) {
    return h('details', { class: 'action' }, head, h('div', { class: 'stack' }, mod.name === 'exec' && a.name === 'shell' ? h('a', { class: 'btn', href: `#/m/${m.id}/term` }, 'Открыть терминал')
      : mod.name === 'screen' ? h('a', { class: 'btn', href: `#/m/${m.id}/screen` }, 'Открыть экран')
      : h('p', { class: 'muted' }, 'Интерактивное действие: из этой формы не запускается.')));
  }
  const box = h('details', { class: 'action', ontoggle() { if (box.open && box.children.length === 1) box.append(build()); } }, head);
  const build = () => {
    const form = argsForm(a.args);
    const who = runAs();
    const file = a.input && h('input', { type: 'file' });
    const error = h('p', { class: 'error', role: 'alert' });
    const out = h('div');
    const go = async () => {
      error.textContent = '';
      let args;
      try {
        args = form.read();
        if (file && !file.files[0]) throw new Error('Выберите файл.');
      } catch (e) { error.textContent = e.message; return; }
      const system = who.value === 'system';
      if ((danger || system) && !(await confirmBox('Выполнить действие?', [h('p', null, title, ' на машине ', bdi(m.name), system ? ', от имени системы' : ''), taskArgs({ module: mod.name, action: a.name, args })], 'Выполнить'))) return;
      if (file) {
        upload({ machine: m.id, module: mod.name, action: a.name, args, label: file.files[0].name, file: file.files[0], run_as: who.value });
        toast('Загрузка началась, ход виден внизу страницы.');
        return;
      }
      const r = await create({ machine: m.id, module: mod.name, action: a.name, args, run_as: who.value }, signal);
      fill(out, taskView(r.id, { signal }));
    };
    return h('div', { class: 'stack' }, form.el, file && field('Файл', file), field('От чьего имени', who), error, h('div', { class: 'row' }, button('Выполнить', go, danger ? 'danger' : 'primary')), out);
  };
  return box;
}

function infoTab({ id, m, signal }) {
  const name = h('input', { value: m.name, maxlength: 128, autocomplete: 'off' });
  const groups = h('input', { value: arr(m.groups).join(', '), autocomplete: 'off' });
  const META = { domain: 'Домен', user: 'Пользователь', install_path: 'Программа', config_sha256: 'Хеш настроек' };
  const facts = h('dl', { class: 'facts' });
  const draw = () => {
    const x = machine(id);
    if (!x) return;
    const row = (k, v) => (v || v === 0) && [h('dt', null, k), h('dd', null, v)];
    fill(facts, row('Имя в сети', bdi(x.hostname)), row('Система', `${osName(x)}, ${clean(x.arch)}`), row('Агент', clean(x.agent_version)),
      row('Права агента', x.privileged ? 'системная служба' : 'обычный пользователь'), row('Вход в систему', x.user_session ? 'пользователь вошёл' : 'никто не вошёл'),
      row('Внешний адрес', clean(x.last_ip)), row('Добавлена', timeEl(x.created_at)), row('Последняя связь', timeEl(x.last_seen)),
      arr(x.net).filter(isObj).map((n) => row('Сеть', `${clean(n.ip)}/${clean(n.prefix)}, ${clean(n.mac)}`)),
      Object.entries(isObj(x.meta) ? x.meta : {}).map(([k, v]) => k === 'uptime_s' && v !== '' && Number.isFinite(Number(v)) ? row('Работала без перезагрузки', `${Math.floor(v / 86400)} д ${Math.floor(v / 3600) % 24} ч ${Math.floor(v / 60) % 60} мин, к моменту подключения`) : row(Object.hasOwn(META, k) ? META[k] : clean(k), bdi(v))));
  };
  const agent = h('div', { class: 'row' });
  const last = h('p', { class: 'wrap', role: 'status', hidden: true });
  const drawAgent = () => { const x = machine(id); const next = x && agentFor(x); fill(agent, next && button(`Обновить агента до ${clean(next.version)}`, () => updateAgent(x), 'primary'));
    const u = isObj(x?.update) ? x.update : null;
    const mark = JSON.stringify(u);
    // Без перемен не перерисовываем: программа чтения с экрана повторяла бы строку.
    if (mark === last.dataset.mark) return;
    last.dataset.mark = mark;
    last.hidden = !u;
    last.classList.toggle('error', u?.state === 'refused' || u?.state === 'failed');
    fill(last, u && [updateText(u), ' ', h('span', { class: 'muted' }, timeEl(u.at))]);
  };
  on('machines', () => { draw(); drawAgent(); }, signal);
  on('updates', drawAgent, signal);
  refresh('updates');
  draw();
  drawAgent();
  const saveInfo = async () => {
    if (!name.value.trim()) throw new Error('Введите имя.');
    await api('PATCH', `/machines/${id}`, { name: name.value.trim(), groups: [...new Set(groups.value.split(',').map((g) => g.trim()).filter(Boolean))] });
    await refresh('machines');
    toast('Сохранено');
  };
  const revoke = async () => {
    await refresh('installers');
    const own = invites().find((x) => !x.revoked && x.id === machine(id)?.invite);
    const others = invites().filter((x) => !x.revoked && x !== own);
    const more = own ? invited(own).filter((x) => x.id !== id) : [];
    const file = own && check(['Отозвать и файл без кода «', bdi(own.name), '»']);
    const ok = await confirmBox('Отозвать доступ машины?', [h('p', null, h('strong', null, bdi(machineName(id))), ' отключится и исчезнет из списка. Её ключ отклоняется навсегда: чтобы вернуть компьютер, удалите на нём агента и поставьте заново установщиком или новой строкой подключения.'),
      h('p', null, 'Сам агент на компьютере останется, но связаться с сервером не сможет.'),
      file && h('div', { class: 'note warn' }, h('p', null, 'Этот компьютер подключили файлом без кода. Если компьютер украли или файл мог на нём остаться, отметьте:'), file.el,
        h('p', { class: 'muted' }, 'Отозванный файл никого больше не подключит, и на флешке тоже. ', isLink(own) && 'Ссылка для скачивания тоже выключится. ', more.length > 0 && ['Подключённые им компьютеры останутся: ', names(more), '.'])),
      others.length > 0 && h('p', null, own ? 'Есть и другие действующие файлы без кода: ' : 'Есть действующие файлы без кода: ', commas(others.map((x) => bdi(x.name))), '. Если такой файл мог остаться на этом компьютере, отзовите и его в разделе «Установщик».'),
      failed.installers && !absent(failed.installers) && note('Не удалось проверить, есть ли действующие файлы без кода. Посмотрите потом в разделе «Установщик»: таким файлом этот компьютер можно подключить снова.')], 'Отозвать', async () => {
      // Сначала файл: иначе между двумя запросами компьютер успел бы подключиться снова.
      if (file?.box.checked) await revokeInvite(own.id);
      await api('DELETE', `/machines/${id}`);
    });
    refresh('installers');
    if (ok) { toast('Доступ отозван'); location.hash = '#/machines'; refresh('machines'); }
  };
  const uninstall = async () => {
    const ok = await confirmBox('Удалить агента с компьютера?', h('p', null, 'Агент на машине ', h('strong', null, bdi(machineName(id))), ' удалит себя, модули и настройки. Управлять этим компьютером через панель будет нельзя, пока вы не поставите агента заново прямо на нём.'), 'Удалить агента', () => run(id, 'core', 'uninstall'));
    if (ok) toast('Агент удаляется. Если через минуту машина не на связи, отзовите её доступ. Если снова на связи, удалить не вышло: закройте программы, открытые из папки модулей, и повторите.', false, 20000);
  };
  return [h('form', { class: 'stack narrow', onsubmit(e) { e.preventDefault(); e.target.querySelector('button').click(); } }, field('Название', name), field('Группы', groups, 'Через запятую. Группе можно дать одну команду сразу.'), h('div', { class: 'row' }, button('Сохранить', saveInfo, 'primary'))),
    h('h2', null, 'Сведения'), h('p', { class: 'muted' }, 'Их сообщает сама машина, сервер их не проверяет.'), facts, last, agent,
    h('h2', null, 'Питание и доступ'), h('div', { class: 'row' }, button('Разбудить', () => wakeUp(machine(id) ?? m)), button('Отозвать доступ', revoke, 'danger'), button('Удалить агента', uninstall, 'danger'))];
}

// ---------- Задачи и журнал ----------

/** Список страницами по `before`: общий для задач и журнала. */
function pages({ signal, load, row, empty, missing, rows = h('ul', { class: 'list' }) }) {
  const foot = h('div', { class: 'row' });
  let last = null;
  let turn = 0;
  const next = async (reset) => {
    const mine = ++turn;
    if (reset) last = null;
    try {
      const got = await load(last);
      if (mine !== turn || signal.aborted) return;
      if (reset) fill(rows);
      add(rows, got.map(row));
      last = got.at(-1)?.id ?? last;
      if (!rows.children.length) fill(rows, h('li', null, h('p', { class: 'muted' }, empty)));
      fill(foot, got.length >= 50 && button('Показать раньше', () => next()));
    } catch (e) {
      if (e.name === 'AbortError' || mine !== turn) return;
      if (reset) fill(rows, h('li', null, absent(e) ? soon(missing) : note(explain(e), ' ', button('Повторить', () => next(true)))));
      else toast(explain(e), true);
    }
  };
  return { el: [rows, foot], reset: () => next(true) };
}

function tasksView({ signal, params: [mid] }) {
  const who = select([['', 'все машины']], '', { 'aria-label': 'Машина', onchange: () => p.reset() });
  const state = select([['', 'любое состояние'], ...Object.entries(STATES).map(([k, [t]]) => [k, t])], '', { 'aria-label': 'Состояние', onchange: () => p.reset() });
  const options = () => { const v = who.value || mid || ''; fill(who, h('option', { value: '' }, 'все машины'), arr(S.machines).map((m) => h('option', { value: m.id }, clean(m.name)))); who.value = v; };
  options();
  on('machines', options, signal);
  let deep = false;
  const p = pages({
    signal, empty: 'Задач нет.', missing: 'Список задач появится позже. Отдельная задача открывается по ссылке рядом с её выводом.',
    async load(before) {
      deep = before !== null;
      const q = new URLSearchParams({ limit: 50 });
      if (who.value) q.set('machine', who.value);
      if (state.value) q.set('state', state.value);
      if (before) q.set('before', before);
      return arr((await api('GET', `/tasks?${q}`, null, { signal })).tasks).filter(isObj);
    },
    row: (t) => h('li', null, h('a', { class: 'line', href: `#/tasks/${Number(t.id)}` }, h('span', { class: 'grow' }, h('code', null, `${clean(t.module)}.${clean(t.action)}`), ' ', h('span', { class: 'muted wrap' }, clip(taskHint(t), 120))),
      h('span', { class: 'muted' }, clip(machineName(t.machine), 50)), badge(t.state, t.error), h('span', { class: 'muted' }, timeEl(t.created_at)))),
  });
  let timer = 0;
  // Пролистанный вглубь список не сбрасываем.
  on('task', () => { if (!deep && !timer) timer = setTimeout(() => { timer = 0; p.reset(); }, 700); }, signal);
  signal.addEventListener('abort', () => clearTimeout(timer));
  p.reset();
  return { title: 'Задачи', el: [h('div', { class: 'bar' }, h('h1', { tabindex: -1 }, 'Задачи'), who, state), p.el] };
}

const clip = (s, n) => (s.length > n ? `${s.slice(0, n)}…` : s);
const taskHint = (t) => clean(isObj(t.args) ? t.args.cmd ?? t.args.path ?? t.args.name ?? '' : '');

function taskPage({ signal, params: [id] }) {
  id = Number(id);
  const again = h('div', { class: 'row' });
  const el = taskView(id, { signal, full: true, async onend(t) {
    // Скрытое сервер не хранит: повтор послал бы «•••».
    if (t.module === 'core' || t.action === 'shell' || t.secret || (t.module === 'screen' && ['view', 'control', 'act'].includes(t.action))) return;
    fill(again, button('Повторить', async () => {
      if (!(await confirmBox('Повторить задачу?', [h('p', null, h('code', null, `${clean(t.module)}.${clean(t.action)}`), ' на машине ', machineName(t.machine), t.run_as === 'system' ? ', от имени системы' : ''), argList(t.args)], 'Повторить'))) return;
      const r = await create({ machine: t.machine, module: t.module, action: t.action, args: t.args, run_as: t.run_as });
      location.hash = `#/tasks/${r.id}`;
    }));
  } });
  return { title: `Задача ${id}`, el: [h('p', null, h('a', { href: '#/tasks' }, 'Задачи')), h('h1', { tabindex: -1 }, `Задача ${id}`), el, again] };
}

const ACTIONS = {
  login: 'Вход в панель', 'login.failed': 'Неудачный вход', logout: 'Выход из панели', 'enroll.create': 'Выдана строка подключения', 'machine.enroll': 'Машина добавлена',
  'machine.update': 'Машина изменена', 'machine.revoke': 'Доступ машины отозван', 'task.create': 'Задача создана', 'task.finish': 'Задача закончена', 'task.send': 'Задача отправлена на машину', 'task.cancel': 'Задача отменена', 'task.input': 'Файл принят сервером', 'module.upload': 'Модуль загружен на сервер',
  'agent.upload': 'Сборка агента загружена на сервер', 'machine.update_offer': 'Обновление агента отправлено', 'machine.update_result': 'Результат обновления агента', 'token.create': 'Токен создан', 'token.delete': 'Токен удалён', 'llm.mode': 'Режим ассистента изменён',
  'llm.stop': 'Стоп: доступ ассистента остановлен', 'llm.decision': 'Ответ на запрос ассистента', 'llm.rule.delete': 'Разрешение «всегда» отозвано', 'llm.grant.delete': 'Разрешение на 15 минут отозвано',
  'installer.create': 'Создан файл без кода', 'installer.revoke': 'Файл без кода отозван', 'installer.pairing': 'Приём подключений по коду', 'installer.link': 'Ссылка на установщик', 'pair.request': 'Компьютер просит подключиться', 'pair.accept': 'Компьютер подключён по коду', 'pair.deny': 'Заявка компьютера отклонена',
  'assistant.create': 'Начато подключение нейросети', 'assistant.file': 'Создан файл для подключения нейросети', 'assistant.claim': 'Нейросеть получила доступ',
  'admin.reset': 'Пароль и код панели сброшены', 'task.refused': 'Задача ассистента отклонена',
  'script.create': 'Сценарий создан', 'script.update': 'Сценарий изменён', 'script.delete': 'Сценарий удалён',
};
const ACTORS = { assistant: 'программа homectl', panel: 'панель', server: 'сервер', agent: 'агент', local: 'на самом сервере' };

function auditView({ signal }) {
  const p = pages({
    signal, empty: 'Журнал пуст.', missing: 'Журнал появится позже.',
    load: async (before) => arr((await api('GET', `/audit?limit=100${before ? `&before=${before}` : ''}`, null, { signal })).entries).filter(isObj),
    row(e) {
      const detail = isObj(e.detail) && Object.keys(e.detail).length ? e.detail : null;
      const line = [h('span', { class: 'grow' }, ACTIONS[e.action] ?? clean(e.action), detail?.module && [' ', h('code', null, `${clean(detail.module)}.${clean(detail.action)}`)], e.action === 'machine.update_result' ? [': ', updateText(detail ?? {})] : e.action === 'installer.link' ? (detail?.enabled ? ' включена' : ' выключена') : detail?.state && [' ', badge(detail.state, detail.error)]),
        h('span', { class: 'muted wrap' }, [e.machine && machineName(e.machine), ACTORS[e.actor] ?? clean(e.actor), e.ip && clean(e.ip)].filter(Boolean).join(', ')), h('span', { class: 'muted' }, timeEl(e.at))];
      return h('li', null, detail || e.task ? h('details', null, h('summary', { class: 'line' }, line), detail && argList(detail), e.task && h('a', { href: `#/tasks/${Number(e.task)}` }, `Задача ${Number(e.task)}`)) : h('div', { class: 'line' }, line));
    },
  });
  p.reset();
  return { title: 'Журнал', el: [h('div', { class: 'bar' }, h('h1', { tabindex: -1 }, 'Журнал'), button('Обновить', p.reset)), h('p', { class: 'muted' }, 'Записи только добавляются: стереть их нельзя.'), p.el] };
}

// ---------- LLM: подтверждения, токены, режимы ----------

const MODES = [['off', 'выключен'], ['readonly', 'только безопасное'], ['ask', 'спрашивать'], ['scripts', 'сценарии'], ['full', 'полный доступ']];
const tokenName = (id) => clean(arr(S.tokens).find((t) => t.id === id)?.name ?? `токен ${id}`);

function approvalsView({ signal }) {
  const list = h('ul', { class: 'cards' });
  const rules = h('div');
  const shown = new Map();
  const draw = () => {
    const wait = stateOf('approvals', 'Запросы ассистента появятся здесь, когда сервер их поддержит.');
    if (wait) { shown.clear(); fill(rules); return void fill(list, h('li', null, wait)); }
    // Карточки сохраняются между обновлениями: кнопка не должна уехать из-под пальца.
    const live = new Set(S.approvals.map((a) => a.id));
    for (const [id, el] of shown) if (!live.has(id)) { el.remove(); shown.delete(id); }
    if (!shown.size) fill(list);
    for (const a of S.approvals) if (!shown.has(a.id)) { const el = card(a); shown.set(a.id, el); list.append(el); }
    for (const a of S.approvals) { const el = shown.get(a.id); el.querySelector('.who').textContent = tokenName(a.token); drawWait(el.querySelector('.wait'), a); }
    if (!shown.size) fill(list, h('li', null, h('p', { class: 'muted' }, 'Сейчас ассистент ничего не просит.')));
    fill(rules, arr(S.rules).length > 0 && [h('h2', null, 'Разрешено всегда'), h('ul', { class: 'list' }, S.rules.filter(isObj).map((r) => h('li', null, h('div', { class: 'row' },
      h('span', { class: 'grow' }, tokenName(r.token), ', ', machineName(r.machine), ': ', h('code', null, `${clean(r.module)}.${clean(r.action)}`), r.run_as === 'system' && ' от имени системы'),
      button('Отозвать', async () => { await api('DELETE', `/approvals/rules/${r.id}`); refresh('approvals'); }, 'danger')), argList(r.args))))]);
  };
  // Строка есть и у машины в сети: появись она потом, кнопки сдвинулись бы.
  const drawWait = (el, a) => {
    el.hidden = !(a.ttl_s > 0 && typeof a.online === 'boolean');
    el.textContent = el.hidden ? '' : a.online ? 'Машина в сети, выполнится сразу.' : `Машина не в сети: выполнится, если появится в течение ${span(a.ttl_s)} после разрешения.`;
  };
  const card = (a) => {
    const left = h('span', { class: 'muted' });
    const tick = () => { left.textContent = a.expires_at > nowS() ? `сгорит через ${span(a.expires_at - nowS())}` : 'срок вышел'; };
    if (a.expires_at) { tick(); const t = setInterval(tick, 1000); signal.addEventListener('abort', () => clearInterval(t)); }
    const say = (decision, done) => async () => {
      try { await api('POST', `/approvals/${a.id}`, { decision }); } catch (e) { if (e.status !== 404 && e.code !== 'already_decided') throw e; done = CODES.already_decided; }
      toast(done);
      await refresh('approvals');
    };
    const sure = (title, text, ok, decision, done) => async () => { if (await confirmBox(title, h('p', null, text), ok)) await say(decision, done)(); };
    const where = machineName(a.machine);
    const secret = arr(a.secret).length > 0 || (a.module === 'screen' && a.action === 'act');
    return h('li', { class: 'card' }, h('div', { class: 'row' }, h('strong', { class: 'grow' }, h('span', { class: 'who' }), ' просит на машине ', where), left),
      h('p', null, h('code', null, `${clean(a.module)}.${clean(a.action)}`), a.run_as === 'system' && h('strong', null, ', от имени системы')), taskArgs(a),
      secret && h('p', { class: 'muted' }, 'Вводимый текст видите только вы: в журнал он не попадёт.'),
      isObj(a.input) && h('p', { class: 'muted wrap' }, `Файл ${bytes(a.input.size)}, SHA-256 ${clean(a.input.sha256)}`),
      h('p', { class: 'wait', hidden: true }),
      h('div', { class: 'row' }, button('Разрешить один раз', say('once', 'Разрешено один раз'), 'primary'), button('Отклонить', say('deny', 'Отклонено')),
        !secret && button('Эту команду всегда', sure('Разрешать всегда?', `Точно такая же команда на машине ${where} больше не будет спрашивать. Отозвать можно на этой странице.`, 'Разрешать всегда', 'always', 'Разрешено всегда')),
        button('Всё на 15 минут', sure('Разрешить всё на 15 минут?', `Ассистент сможет выполнять на машине ${where} любые команды без вопросов. Прервать можно кнопкой «Стоп».`, 'Разрешить', '15m', 'Разрешено на 15 минут'))));
  };
  on('approvals', draw, signal);
  on('tokens', draw, signal);
  on('machines', () => refresh('approvals'), signal);
  refresh('approvals');
  draw();
  return { title: 'Подтверждения', el: [h('div', { class: 'bar' }, h('h1', { tabindex: -1 }, 'Подтверждения'), stopButton()), list, rules] };
}

function stopButton() {
  return button('Стоп', async () => {
    await api('POST', '/llm/stop');
    refresh('tokens');
    refresh('approvals');
    const link = (href, text) => h('a', { href, onclick(e) { e.currentTarget.closest('dialog').close(); } }, text);
    await dialog({ title: 'Ассистент остановлен', ok: null, cancel: 'Понятно', body: [
      h('p', null, 'Его задачи отменены, полный доступ и разрешения на 15 минут сняты.'),
      h('p', null, 'Без вопросов по-прежнему выполняются:'),
      h('ul', { class: 'list' },
        h('li', null, 'безопасные действия на машинах, где доступ не выключен'),
        h('li', null, 'команды, разрешённые навсегда; отозвать: ', link('#/approvals', 'Подтверждения, «Разрешено всегда»')),
        h('li', null, 'сценарии на машинах в режиме «Сценарии»; сменить режим: ', link('#/llm', 'Ассистент')))] });
  }, 'danger solid');
}

/** Кто, куда и с какими правами: одна строка на нейросеть и машину. */
function accessTable() {
  const title = Object.fromEntries(MODES);
  const rows = arr(S.tokens).filter((t) => !isObj(t.connect) || t.connect.state === 'connected').flatMap((t) => arr(t.machines).map((mid) => {
    const now = modeOf(t, mid);
    const grant = arr(S.grants).find((g) => g.token === t.id && g.machine === mid && g.expires_at > nowS());
    const open = now.mode === 'full' || grant;
    return h('tr', null, h('td', null, bdi(t.name)), h('td', null, machineName(mid)),
      h('td', null, open ? h('span', { class: 'badge bad' }, now.mode === 'full' ? 'полный, без вопросов' : 'всё разрешено') : title[now.mode] ?? clean(now.mode)),
      h('td', null, now.mode === 'full' ? now.expires_at ? when(now.expires_at) : 'бессрочно' : grant ? when(grant.expires_at) : ''));
  }));
  return rows.length > 0 && [h('h2', null, 'Кто что может'), h('table', { class: 'access' }, h('thead', null, h('tr', null, ['Нейросеть', 'Машина', 'Доступ', 'До'].map((t) => h('th', null, t)))), h('tbody', null, rows)), h('h2', null, 'Настройка')];
}

const modeOf = (t, mid) => {
  const x = arr(t.modes).find((r) => isObj(r) && r.machine === mid);
  return x && !(x.expires_at && x.expires_at < nowS()) ? x : { mode: x?.after ?? 'ask' };
};

function llmView({ signal }) {
  const list = h('ul', { class: 'cards' });
  const access = h('div', { class: 'stack' });
  let sig = null;
  let seen = '';
  const drawAccess = () => {
    // Раз в полминуты: срок доступа выходит сам, без события.
    const mark = JSON.stringify([S.tokens, S.grants, arr(S.machines).map((m) => [m.id, m.name]), Math.floor(nowS() / 30)]);
    if (mark === seen) return;
    seen = mark;
    fill(access, accessTable());
  };
  const clock = setInterval(drawAccess, 30000);
  signal.addEventListener('abort', () => clearInterval(clock));
  const draw = () => {
    const wait = stateOf('tokens', 'Доступ для ассистента появится здесь, когда сервер его поддержит.');
    if (wait) { sig = null; return void fill(list, h('li', null, wait)); }
    const mark = JSON.stringify([S.tokens, arr(S.machines).map((m) => [m.id, m.name])]);
    if (mark === sig) return;
    sig = mark;
    fill(list, S.tokens.length ? S.tokens.map(tokenCard) : h('li', null, note('Пока ничего не подключено. Нажмите «Подключить нейросеть»: она получит доступ к выбранным машинам, а на опасные действия будет спрашивать разрешение. «Новый токен» нужен для своих программ.')));
  };
  const setMode = async (t, mid, mode, ttl) => { await api('PUT', `/tokens/${t.id}/modes/${mid}`, mode === 'full' ? { mode, ttl_s: ttl } : { mode }); refresh('approvals'); await refresh('tokens'); };
  const tokenCard = (t) => h('li', { class: 'card' },
    h('div', { class: 'row' }, h('h2', { class: 'grow' }, bdi(t.name)), button('Удалить', async () => {
      if (await confirmBox('Удалить токен?', h('p', null, bdi(t.name), ' сразу потеряет доступ. Вернуть этот же токен нельзя, только создать новый.'), 'Удалить', () => api('DELETE', `/tokens/${t.id}`))) { refresh('tokens'); refresh('approvals'); }
    }, 'quiet danger')),
    isObj(t.connect) && h('div', { class: 'row' }, h('span', { class: `grow ${t.connect.state === 'failed' ? 'error' : 'muted'}` }, CONNECT[t.connect.state] ?? clean(t.connect.state)),
      (t.connect.state !== 'connected' || t.connect.result) && button(t.connect.state === 'connected' ? 'Сообщение для нейросети' : t.connect.state === 'connecting' ? 'Показать' : 'Продолжить', () => connectBox(t.id))),
    (!isObj(t.connect) || t.connect.state === 'connected') && h('p', { class: 'muted wrap' }, 'Действия: ', Array.isArray(t.actions) ? t.actions.includes('*') ? 'любые' : t.actions.map(clean).join(', ') || 'никакие' : 'любые'),
    (!isObj(t.connect) || t.connect.state === 'connected') && h('ul', { class: 'list' }, arr(t.machines).map((mid) => {
      const now = modeOf(t, mid);
      const s = select(MODES, now.mode, { 'aria-label': `Режим: ${machineName(mid)}`, async onchange() {
        const mode = s.value;
        try {
          if (mode === 'full') {
            const ttl = select(TERMS, 3600);
            const ok = await dialog({ title: 'Включить полный доступ?', danger: true, ok: 'Включить', body: [h('p', null, bdi(t.name), ' сможет выполнять на машине ', machineName(mid), ' любые команды без вопросов.'), field('На сколько', ttl)],
              submit: () => setMode(t, mid, mode, ttl.value ? Number(ttl.value) : null) });
            if (!ok) s.value = now.mode;
          } else { await setMode(t, mid, mode); toast('Режим изменён'); }
        } catch (e) { s.value = now.mode; toast(explain(e), true); }
      } });
      return h('li', null, h('div', { class: 'row' }, h('span', { class: 'grow' }, machineName(mid)), now.mode === 'full' && h('span', { class: 'badge bad' }, now.expires_at ? `до ${when(now.expires_at)}` : 'бессрочно'), s));
    })));
  on('tokens', draw, signal);
  on('machines', draw, signal);
  for (const k of ['tokens', 'machines', 'approvals']) on(k, drawAccess, signal);
  if (!S.modules) refresh('modules');
  refresh('tokens');
  draw();
  drawAccess();
  return { title: 'Ассистент', el: [h('div', { class: 'bar' }, h('h1', { tabindex: -1 }, 'Ассистент'), stopButton(), button('Подключить нейросеть', connectAssistant, 'primary'), button('Новый токен', addToken)),
    access, list, h('details', null, h('summary', null, 'Что значат режимы'), h('dl', { class: 'facts' }, [
      ['Выключен', 'ассистент не может ничего'], ['Только безопасное', 'опасные действия отклоняются'], ['Спрашивать', 'опасные действия ждут вашего подтверждения'],
      ['Сценарии', 'сохранённые вами сценарии выполняются, остальное спрашивает'], ['Полный доступ', 'всё выполняется без вопросов']].map(([k, v]) => [h('dt', null, k), h('dd', null, v)])))] };
}

function machineChecks(chosen = []) {
  const all = arr(S.machines).map((m) => ({ id: m.id, ...check(bdi(m.name), { checked: chosen.includes(m.id) }) }));
  return { el: h('fieldset', { class: 'field' }, h('legend', null, 'Машины'), all.length ? all.map((x) => x.el) : h('p', { class: 'muted' }, 'Машин пока нет.')), read: () => all.filter((x) => x.box.checked).map((x) => x.id) };
}

const TERMS = [[3600, '1 час'], [14400, '4 часа'], [86400, 'сутки'], ['', 'бессрочно']];
const CONNECT = { new: 'Не подключена: файл ещё не скачан', waiting: 'Ждёт запуска файла', claimed: 'Файл запущен, проверяется связь', connecting: 'Подключается…', connected: 'Подключена', failed: 'Не подключена' };

async function connectAssistant() {
  const name = h('input', { maxlength: 128, autocomplete: 'off', placeholder: 'Codex' });
  const all = arr(S.machines);
  const hosts = [...all.filter((m) => m.online), ...all.filter((m) => !m.online)];
  const host = select([...hosts.map((m) => [m.id, `${clean(m.name)}${m.online ? '' : ' (не в сети)'}`]), ['', 'На другом компьютере, скачаю файл']], hosts[0]?.online ? hosts[0].id : '');
  const machines = machineChecks();
  machines.el.querySelector('legend').textContent = 'Какими машинами управляет';
  const term = field('На сколько', select(TERMS, 3600));
  const ttl = term.querySelector('select');
  const full = h('div', { class: 'stack', hidden: true }, term, h('div', { class: 'note warn' }, 'Нейросеть сможет выполнять на отмеченных машинах любые команды без вопросов: менять и удалять файлы, ставить программы. Прервать можно кнопкой «Стоп».'));
  const mode = select([['ask', 'Спрашивать'], ['full', 'Полный доступ']], 'ask', { onchange() { full.hidden = mode.value !== 'full'; } });
  const made = await dialog({
    title: 'Подключить нейросеть', ok: 'Подключить',
    body: [field('Имя', name, 'Любое, чтобы отличать её от других.'), field('Где она работает', host), machines.el, field('Режим', mode, '«Спрашивать»: опасные действия ждут вашего подтверждения.'), full,
      h('p', { class: 'muted' }, 'Нейросеть, которая запускает команды от вашего имени, может прочитать и другие файлы в папке .homectl на своём компьютере.')],
    async submit() {
      if (!name.value.trim()) throw new Error('Введите имя.');
      const ids = machines.read();
      if (!ids.length) throw new Error('Отметьте хотя бы одну машину.');
      return api('POST', '/assistants', { name: name.value.trim(), machines: ids, mode: mode.value, ttl_s: mode.value === 'full' && ttl.value ? Number(ttl.value) : null, host: host.value ? Number(host.value) : null });
    },
  });
  if (!made) return;
  await refresh('tokens');
  await connectBox(made.id);
}

/** Как идёт подключение; окно можно закрыть и открыть снова. */
function connectBox(id) {
  const over = new AbortController();
  const el = h('div', { class: 'stack', role: 'status' });
  const targets = arr(S.modules).filter((m) => m.name === CONNECTS && m.uploaded && m.signed);
  const systems = [...new Set(targets.map((m) => m.target))].sort((a, b) => Number(b.includes('-windows')) - Number(a.includes('-windows')));
  const target = select(systems.map((t) => [t, platform(t)]), systems[0]);
  const again = async () => {
    await api('POST', `/assistants/${id}/repeat`);
    await refresh('tokens');
  };
  const download = async () => {
    try {
      const r = await request('POST', `/assistants/${id}/file`, { target: target.value }, { timeout: 300000 });
      const blob = await r.blob().catch(() => { throw new ApiError(0, 'offline', 'Связь оборвалась, файл не скачан.'); });
      saveAs(blob, target.value.includes('-linux') ? 'astward-remote-connect' : 'astward-remote-connect.exe');
    } finally { await refresh('tokens'); }
  };
  const file = (text) => !systems.length ? note(CODES.no_assistant_module) : [systems.length > 1 && field('Система на том компьютере', target), h('div', { class: 'row' }, button(text, download, 'primary')),
    h('p', null, 'На том компьютере откройте файл двойным щелчком. Если Windows покажет синее окно, нажмите «Подробнее», затем «Выполнить в любом случае». В Linux запустите его в терминале: ', h('code', null, 'chmod +x astward-remote-connect && ./astward-remote-connect')),
    h('p', { class: 'muted' }, 'Файл действует один час и один раз. Не пересылайте его чужим: кто его запустит первым, тот и получит доступ.')];
  let mark = '';
  const draw = () => {
    const t = arr(S.tokens).find((x) => x.id === id);
    const c = t?.connect;
    const next = JSON.stringify([c ?? null]);
    if (next === mark) return;
    mark = next;
    if (!isObj(c)) return void fill(el, h('p', null, 'Этой записи больше нет.'));
    if (c.state === 'connecting') {
      const where = machineName(c.host);
      return void fill(el, h('p', null, c.installing ? `Ставлю модуль на машину ${where}…` : `Подключаю на машине ${where}…`), h('p', { class: 'muted' }, 'Обычно это меньше минуты. Окно можно закрыть, подключение продолжится.'));
    }
    if (c.state === 'connected') {
      const text = typeof c.result?.message === 'string' ? c.result.message : '';
      if (!text) return void fill(el, h('p', null, 'Подключена. Сообщение для нейросети напечатала программа на том компьютере.'));
      const line = h('textarea', { readonly: true, rows: 8, 'aria-label': 'Сообщение для нейросети', value: text, onfocus() { this.select(); } });
      return void fill(el, h('p', null, 'Готово. Отправьте нейросети это сообщение:'), line, h('div', { class: 'row' }, button('Скопировать', () => copy(line.value), 'primary')));
    }
    if (c.state === 'failed' && c.host) {
      const code = String(c.error?.code ?? '');
      const own = { no_user_session: 'На том компьютере никто не вошёл в систему. Войдите в Windows и повторите.', timeout: 'Компьютер не успел ответить.', lost: 'Связь с компьютером оборвалась.', cancelled: 'Подключение отменили.', expired: 'Компьютер не в сети.' };
      return void fill(el, h('p', { class: 'error' }, own[code] ?? (byCode(code, c.error?.message) || 'Не получилось.')), h('div', { class: 'row' }, button('Повторить', again, 'primary')));
    }
    if (c.state === 'waiting') return void fill(el, h('p', null, `Файл скачан и ждёт запуска до ${when(c.until)}. Это окно покажет, когда нейросеть подключится.`), h('details', null, h('summary', null, 'Скачать другой файл'), h('p', null, 'Прежний файл перестанет действовать.'), file('Скачать заново')));
    if (c.state === 'claimed') return void fill(el, h('p', null, `Файл запустили, но программа ещё не связалась с сервером. Если этого не случится до ${when(c.until)}, доступ пропадёт.`), h('details', null, h('summary', null, 'Скачать другой файл'), h('p', null, 'Прежний доступ пропадёт сразу.'), file('Скачать заново')));
    fill(el, c.state === 'failed' && h('p', { class: 'error' }, c.error?.code === 'no_contact' ? 'Файл запустили, но программа не связалась с сервером. Доступ отменён, скачайте файл ещё раз.' : 'Файл не запустили вовремя, он больше не действует.'), file('Скачать файл'));
  };
  on('tokens', draw, over.signal);
  draw();
  return dialog({ title: 'Подключение нейросети', body: el, ok: null, cancel: 'Закрыть', onclose: () => over.abort() });
}

async function addToken() {
  const name = h('input', { maxlength: 128, autocomplete: 'off', placeholder: 'Claude' });
  const machines = machineChecks();
  const names = [...new Set([...arr(S.modules).filter((m) => m.name !== CONNECTS).flatMap((m) => m.actions.filter((a) => !a.interactive).map((a) => `${m.name}.${a.name}`)), 'core.wol'])].sort();
  const sum = h('summary');
  const tally = () => { sum.textContent = `Действия: отмечено ${acts.filter((x) => x.box.checked).length} из ${acts.length}`; };
  const acts = names.map((n) => ({ n, ...check(h('code', null, clean(n)), { checked: true, onchange: () => tally() }) }));
  tally();
  const r = await dialog({
    title: 'Новый токен', ok: 'Создать', body: [field('Название', name), machines.el, h('details', null, sum, h('div', null, acts.map((x) => x.el)))],
    async submit() {
      if (!name.value.trim()) throw new Error('Введите название.');
      const ids = machines.read();
      if (!ids.length) throw new Error('Отметьте хотя бы одну машину.');
      const actions = acts.filter((x) => x.box.checked).map((x) => x.n);
      if (!actions.length) throw new Error('Отметьте хотя бы одно действие.');
      return api('POST', '/tokens', { name: name.value.trim(), machines: ids, actions });
    },
  });
  if (!r) return;
  refresh('tokens');
  const line = h('textarea', { class: 'mono', readonly: true, rows: 2, 'aria-label': 'Токен', value: String(r.token ?? ''), onfocus() { this.select(); } });
  await dialog({ title: 'Токен создан', ok: null, cancel: 'Я сохранил токен', body: [h('p', null, 'Он показывается один раз. Кто его знает, тот управляет машинами в пределах заданных режимов.'), line, h('div', { class: 'row' }, button('Скопировать', () => copy(line.value), 'primary'))] });
}

// ---------- Сценарии ----------

function scriptsView({ signal }) {
  const list = h('ul', { class: 'cards' });
  const draw = () => {
    const wait = stateOf('scripts', 'Сценарии появятся здесь, когда сервер их поддержит.');
    if (wait) return void fill(list, h('li', null, wait));
    fill(list, S.scripts.length ? S.scripts.map((s) => {
      const out = h('div', { class: 'stack' });
      return h('li', { class: 'card' }, h('div', { class: 'row' }, h('h2', { class: 'grow' }, bdi(s.name)),
        button('Запустить', () => start(s, out), 'primary'), button('Изменить', () => edit(s)), button('Удалить', async () => {
          if (await confirmBox('Удалить сценарий?', h('p', null, bdi(s.name)), 'Удалить', () => api('DELETE', `/scripts/${s.id}`))) refresh('scripts');
        }, 'quiet danger')),
      h('p', { class: 'muted' }, h('code', null, `${clean(s.module)}.${clean(s.action)}`), s.run_as === 'system' && ', от имени системы', ', ', arr(s.machines).map(machineName).join(', ') || 'машины не выбраны'), argList(s.args), out);
    }) : h('li', null, note('Сценариев нет. Сценарий это сохранённое действие с готовыми параметрами: его можно запустить одной кнопкой или доверить ассистенту.')));
  };
  const start = async (s, out) => {
    const machines = arr(s.machines).filter((mid) => machine(mid));
    if (!machines.length) throw new Error('У сценария не выбраны машины.');
    const picks = machines.map((mid) => ({ mid, ...check([bdi(machineName(mid)), machine(mid).online ? '' : ', не в сети'], { checked: machine(mid).online }) }));
    // Переживает ошибку на одной из машин: на остальных повторное нажатие не запустит сценарий снова.
    const made = new Map();
    const ids = await confirmBox(`Запустить «${clean(s.name)}»?`, [argList(s.args), picks.map((p) => p.el)], 'Запустить', async () => {
      const on_ = picks.filter((p) => p.box.checked);
      if (!on_.length) throw new Error('Отметьте хотя бы одну машину.');
      for (const p of on_) if (!made.has(p.mid)) made.set(p.mid, (await create({ machine: p.mid, script_id: s.id })).id);
      return [...made];
    });
    if (ids) fill(out, ids.map(([mid, id]) => h('div', null, h('h3', null, machineName(mid)), taskView(id, { signal }))));
  };
  const edit = async (s) => {
    if (!S.modules) await refresh('modules');
    const acts = new Map();
    for (const m of arr(S.modules)) for (const a of m.actions) if (m.name !== CONNECTS && !a.interactive && !a.input && !a.args.some((x) => x.secret)) acts.set(`${m.name}.${a.name}`, [m, a]);
    if (s && !acts.has(`${s.module}.${s.action}`)) acts.set(`${s.module}.${s.action}`, [{ name: s.module, title: '' }, { name: s.action, title: '', args: Object.keys(s.args ?? {}).map((n) => ({ name: n, title: '', type: 'json', required: false })) }]);
    if (!acts.size) throw new Error('Сервер пока не отдал описания модулей, выбирать не из чего.');
    const name = h('input', { value: s?.name ?? '', maxlength: 128, autocomplete: 'off' });
    const box = h('div');
    let form;
    const pick = select([...acts].map(([k, [m, a]]) => [k, clean(a.title ? `${m.title || m.name}: ${a.title}` : k)]), s ? `${s.module}.${s.action}` : acts.has('exec.run') ? 'exec.run' : [...acts.keys()][0], { onchange: () => draw2() });
    const draw2 = () => { form = argsForm(acts.get(pick.value)[1].args, s && pick.value === `${s.module}.${s.action}` ? s.args : {}); fill(box, form.el); };
    draw2();
    const who = runAs(s?.run_as);
    const machines = machineChecks(arr(s?.machines));
    const ok = await dialog({ title: s ? 'Изменить сценарий' : 'Новый сценарий', ok: 'Сохранить', wide: true, body: [field('Название', name), field('Действие', pick), box, field('От чьего имени', who), machines.el],
      async submit() {
        if (!name.value.trim()) throw new Error('Введите название.');
        const [m, a] = acts.get(pick.value);
        const body = { name: name.value.trim(), module: m.name, action: a.name, args: form.read(), run_as: who.value, machines: machines.read() };
        await (s ? api('PUT', `/scripts/${s.id}`, body) : api('POST', '/scripts', body));
      } });
    if (ok) refresh('scripts');
  };
  on('scripts', draw, signal);
  refresh('scripts');
  draw();
  return { title: 'Сценарии', el: [h('div', { class: 'bar' }, h('h1', { tabindex: -1 }, 'Сценарии'), button('Новый сценарий', () => edit(null), 'primary')), list] };
}

// ---------- Пакеты на сервере ----------

function packagesView({ signal }) {
  const list = h('ul', { class: 'list' });
  const draw = () => {
    const wait = stateOf('modules', 'Список модулей появится позже.');
    if (wait) return void fill(list, h('li', null, wait));
    const have = S.modules.filter((x) => x.uploaded);
    fill(list, have.length ? have.map((x) => h('li', null, h('div', { class: 'row' }, h('span', { class: 'grow' }, named(x.title, x.name), ' ', h('span', { class: 'muted wrap' }, `${clean(x.version)}, ${clean(x.target)}, ${bytes(x.size)}`)), !x.signed && h('span', { class: 'badge bad' }, 'без подписи'))))
      : h('li', null, h('p', { class: 'muted' }, 'На сервере нет ни одного модуля.')));
  };
  const form = (path, done) => {
    const parts = [['manifest', 'Манифест (manifest.json)'], ['signature', 'Подпись (manifest.sig)'], ['binary', 'Программа']].map(([k, t]) => ({ k, t, input: h('input', { type: 'file' }) }));
    const state = h('p', { role: 'status', class: 'muted' });
    return h('div', { class: 'stack narrow' }, parts.map((p) => field(p.t, p.input)), h('div', { class: 'row' }, button('Загрузить', async () => {
      const data = new FormData();
      for (const p of parts) {
        const f = p.input.files[0];
        if (!f && p.k !== 'signature') { p.input.focus(); throw new Error(`Выберите файл: ${p.t}.`); }
        if (f) data.append(p.k, f);
      }
      if (!data.has('signature')) {
        if (path !== '/modules') throw new Error('Обновление агента принимается только с подписью.');
        if (!(await confirmBox('Загрузить без подписи?', h('p', null, 'Такой модуль поставится только на машины, где это явно разрешено.'), 'Загрузить'))) return;
      }
      state.textContent = 'Загружаем…';
      try { await api('POST', path, data, { timeout: 600000 }); } finally { state.textContent = ''; }
      for (const p of parts) p.input.value = '';
      toast(done);
      refresh(path === '/modules' ? 'modules' : 'updates');
    }, 'primary')), state);
  };
  const agents = h('ul', { class: 'list' });
  const drawAgents = () => {
    const wait = stateOf('updates', 'Обновления агента появятся позже.');
    fill(agents, wait ? h('li', null, wait) : S.updates.length ? S.updates.map((x) => h('li', null, h('div', { class: 'row' }, h('span', { class: 'grow wrap' }, clean(x.version), ' ', h('span', { class: 'muted' }, `${platform(x.target)}, ${bytes(x.size)}`)), h('span', { class: 'muted' }, timeEl(x.added_at)))))
      : h('li', null, h('p', { class: 'muted' }, 'На сервере нет ни одной сборки агента: новым машинам её придётся переносить самим.')));
  };
  on('updates', drawAgents, signal);
  refresh('updates');
  drawAgents();
  on('modules', draw, signal);
  refresh('modules');
  draw();
  return { title: 'Модули', el: [h('h1', { tabindex: -1 }, 'Модули на сервере'), h('p', { class: 'muted' }, 'Отсюда машины берут модули. Поставить модуль можно на странице машины.'), list,
    h('details', { class: 'action' }, h('summary', null, 'Загрузить модуль'), form('/modules', 'Модуль загружен')), h('h2', null, 'Агент'), h('p', { class: 'muted' }, 'Эти сборки сервер отдаёт новым машинам и ставит на прежние по кнопке на странице машины.'), agents, h('details', { class: 'action' }, h('summary', null, 'Загрузить обновление агента'), form('/agent-updates', 'Обновление загружено'))] };
}

// ---------- Установщик и заявки ----------

/** Отдаёт браузеру скачанное и убирает за собой. */
function saveAs(blob, name) {
  const url = URL.createObjectURL(blob);
  const a = h('a', { href: url, download: name, hidden: true });
  document.body.append(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 60000);
}

/**
 * QR-код (байты, коррекция L, версии 1-5: у них один блок). null: текст длиннее 106 байт.
 * Возвращает строки из true и false.
 */
function qrCode(text) {
  const bytes = [...new TextEncoder().encode(text)];
  const DATA = [19, 34, 55, 80, 108];
  const CHECK = [7, 10, 15, 20, 26];
  const version = DATA.findIndex((n) => bytes.length + 2 <= n) + 1;
  if (!version) return null;
  const [total, checks, size] = [DATA[version - 1], CHECK[version - 1], 17 + 4 * version];
  // Вид 4, длина и байты сдвинуты на полбайта; хвост заполняют 0xEC и 0x11.
  const nibbles = [4, bytes.length >> 4, bytes.length & 15, ...bytes.flatMap((b) => [b >> 4, b & 15]), 0];
  const words = [];
  for (let i = 0; i < nibbles.length; i += 2) words.push((nibbles[i] << 4) | nibbles[i + 1]);
  for (let i = 0; words.length < total; i++) words.push(i % 2 ? 0x11 : 0xec);
  // Код Рида-Соломона над GF(256), многочлен 0x11d.
  const exp = [1];
  for (let i = 1; i < 255; i++) { const x = exp[i - 1] << 1; exp.push(x > 255 ? x ^ 0x11d : x); }
  const mul = (a, b) => (a && b ? exp[(exp.indexOf(a) + exp.indexOf(b)) % 255] : 0);
  let gen = [1];
  for (let i = 0; i < checks; i++) gen = [...gen, 0].map((x, j) => x ^ (j ? mul(gen[j - 1], exp[i]) : 0));
  const rest = [...words, ...Array(checks).fill(0)];
  for (let i = 0; i < total; i++) { const lead = rest[i]; gen.forEach((g, j) => { rest[i + j] ^= mul(g, lead); }); }
  const bits = [...words, ...rest.slice(total)].flatMap((w) => [7, 6, 5, 4, 3, 2, 1, 0].map((i) => ((w >> i) & 1) === 1));

  const m = Array.from({ length: size }, () => Array(size));
  const put = (r, c, on) => { if (r >= 0 && c >= 0 && r < size && c < size) m[r][c] = on; };
  for (const [r0, c0] of [[3, 3], [3, size - 4], [size - 4, 3]]) {
    for (let r = -4; r <= 4; r++) for (let c = -4; c <= 4; c++) { const d = Math.max(Math.abs(r), Math.abs(c)); put(r0 + r, c0 + c, d !== 2 && d !== 4); }
  }
  if (version > 1) for (let r = -2; r <= 2; r++) for (let c = -2; c <= 2; c++) put(size - 7 + r, size - 7 + c, Math.max(Math.abs(r), Math.abs(c)) !== 1);
  for (let i = 8; i < size - 8; i++) { m[6][i] = i % 2 === 0; m[i][6] = i % 2 === 0; }
  // Сведения о формате: коррекция L, маска 0. Число посчитано заранее.
  const format = 0b111011111000100;
  for (let i = 0; i < 15; i++) {
    const on = ((format >> i) & 1) === 1;
    if (i < 8) { m[i < 6 ? i : i + 1][8] = on; m[8][size - 1 - i] = on; } else { m[8][i === 8 ? 7 : 14 - i] = on; m[size - 15 + i][8] = on; }
  }
  m[size - 8][8] = true;
  // Данные змейкой по два столбца справа налево, шестой столбец занят.
  let at = 0;
  for (let right = size - 1, up = true; right > 0; right -= 2, up = !up) {
    if (right === 6) right--;
    for (let i = 0; i < size; i++) for (const c of [right, right - 1]) {
      const r = up ? size - 1 - i : i;
      if (m[r][c] === undefined) m[r][c] = (bits[at++] ?? false) !== ((r + c) % 2 === 0);
    }
  }
  return m;
}

/** Всегда тёмный на белом, с полем в четыре клетки: иначе камеры его не видят. */
function qrImage(text, label) {
  const m = qrCode(text);
  if (!m) return null;
  const el = (name, attrs) => { const e = document.createElementNS('http://www.w3.org/2000/svg', name); for (const [k, v] of Object.entries(attrs)) e.setAttribute(k, v); return e; };
  const n = m.length + 8;
  const svg = el('svg', { viewBox: `0 0 ${n} ${n}`, class: 'qr', role: 'img', 'aria-label': label, 'shape-rendering': 'crispEdges' });
  const d = m.flatMap((row, r) => row.map((on, c) => (on ? `M${c + 4} ${r + 4}h1v1h-1z` : ''))).join('');
  svg.append(el('rect', { width: n, height: n, fill: '#fff' }), el('path', { d, fill: '#000' }));
  return svg;
}

const invites = () => arr(S.installers?.invites).filter(isObj);
const isLink = (x) => S.installers?.link?.enabled === true && x.id === S.installers.link.invite;
const invited = (x) => arr(S.machines).filter((m) => m.invite === x.id);
const commas = (items) => items.map((x, i) => [i > 0 && ', ', x]);
const names = (machines, href) => commas(machines.map((m) => (href ? h('a', { href: `#/m/${m.id}` }, bdi(m.name)) : bdi(m.name))));

async function revokeInvite(id) {
  // 404: уже отозван, например в другой вкладке.
  try { await api('DELETE', `/installers/${encodeURIComponent(id)}`); } catch (e) { if (e.status !== 404) throw e; }
}

/** Заявки компьютеров, запустивших установщик «с кодом». */
function pairingCards(signal) {
  const el = h('ul', { class: 'cards' });
  const shown = new Map();
  const closed = new Set();
  const draw = () => {
    const now = arr(S.pairings).filter((p) => !closed.has(p.id));
    const live = new Set(now.map((p) => p.id));
    for (const [id, c] of shown) if (!live.has(id)) { c.el.remove(); shown.delete(id); }
    // Карточка живёт между обновлениями: в ней набирают имя, и кнопка не должна уехать из-под пальца.
    for (const p of now) {
      if (!shown.has(p.id)) { const c = card(p); shown.set(p.id, c); el.append(c.el); }
      shown.get(p.id).update(p);
    }
    el.hidden = !el.children.length;
  };
  const card = (first) => {
    let p = first;
    const phone = p.os === 'android';
    const left = h('span', { class: 'muted' });
    const link = h('p', { class: 'muted' });
    const tick = () => { left.textContent = p.expires_at > nowS() ? `ещё ${span(p.expires_at - nowS())}` : 'срок вышел'; };
    const update = (next) => {
      p = next;
      link.textContent = p.os === 'android' ? 'Когда подключите, вернитесь в приложение на телефоне.' : p.online === false ? 'Компьютер сейчас не на связи. Не закрывайте на нём окно установки и проверьте интернет.' : 'Окно установки на том компьютере открыто и ждёт вашего ответа.';
      tick();
    };
    const t = setInterval(tick, 1000);
    signal.addEventListener('abort', () => clearInterval(t));
    const name = h('input', { maxlength: 64, autocomplete: 'off', value: clean(p.hostname) });
    const answer = async (body) => {
      try {
        return await api('POST', `/pairings/${encodeURIComponent(p.id)}`, body);
      } catch (e) {
        if (e.status !== 404 && e.status !== 409) throw e;
        refresh('pairings');
        throw new Error('Заявка уже закрыта или её срок вышел. Запустите установщик на том компьютере ещё раз.');
      }
    };
    const finish = () => { closed.add(p.id); shown.delete(p.id); clearInterval(t); refresh('pairings'); };
    const accept = async () => {
      const label = name.value.trim();
      const r = await answer(label ? { decision: 'accept', name: label } : { decision: 'accept' });
      // Занятое имя сервер дополняет номером.
      await refresh('machines');
      const a = h('a', { href: `#/m/${Number(r.machine)}` }, 'Открыть компьютер');
      fill(li, h('p', { role: 'status' }, h('strong', null, 'Подключено: ', bdi(machine(r.machine)?.name ?? (label || p.hostname)), '. '), 'Модули ставятся сами и скоро появятся на странице компьютера. ', a));
      finish();
      a.focus();
    };
    const deny = async () => { await answer({ decision: 'deny' }); li.remove(); finish(); draw(); toast('Отклонено'); };
    const li = h('li', { class: 'card pairing' },
      h('div', { class: 'row' }, h('h2', { class: 'grow' }, phone ? 'Телефон ' : 'Компьютер ', bdi(p.hostname), ' просит подключиться'), left),
      h('p', null, 'Код ', h('strong', { class: 'pin', 'aria-label': clean(p.code).split('').join(' ') }, clean(p.code))),
      h('p', null, phone ? 'Сверьте код с экраном телефона. Код другой или вы ничего не запускали: отклоните.' : 'Сверьте код с экраном того компьютера. Код другой или вы ничего не запускали: отклоните.'),
      h('dl', { class: 'facts' }, [['Система', `${osName(p)}, ${clean(p.arch)}`], ['Адрес', clean(p.ip)], ['Пользователь', p.user && bdi(p.user)],
        ['Права', !phone && (p.privileged ? 'администратор' : 'без прав администратора: будет работать только после входа этого пользователя')]].map(([k, v]) => v && [h('dt', null, k), h('dd', null, v)])),
      h('p', { class: 'muted' }, 'Имя, систему и пользователя компьютер сообщил сам, проверить их нельзя. Верить можно только совпавшему коду.'),
      link,
      field(phone ? 'Как назвать телефон' : 'Как назвать компьютер', name),
      h('div', { class: 'row' }, button('Подключить', accept, 'primary'), button('Отклонить', deny)));
    update(p);
    return { el: li, update };
  };
  on('pairings', draw, signal);
  refresh('pairings');
  draw();
  return el;
}

function installView({ signal }) {
  const body = h('div', { class: 'stack' });
  const files = h('div', { class: 'stack' });
  const off = h('p', { class: 'muted', role: 'status' });
  const accepting = check('Принимать подключения по коду', { async onchange() {
    const { box } = accepting;
    box.disabled = true;
    try { await api('PUT', '/installers/pairing', { enabled: box.checked }); } catch (e) { toast(explain(e), true); }
    await refresh('installers');
    box.disabled = false;
    draw();
    if (document.activeElement === document.body) box.focus();
  } });
  const codes = h('div', { hidden: true }, accepting.el, off);
  const get = async (target, spec) => {
    const r = await request('POST', '/installers/download', { target, ...spec }, { signal, timeout: 300000 });
    const blob = await r.blob().catch(() => { throw new ApiError(0, 'offline', 'Связь оборвалась, файл не скачан.'); });
    saveAs(blob, { windows: 'astward-remote-setup.exe', android: 'astward-remote.apk' }[osOf(target)] ?? 'astward-remote-setup');
    toast('Файл скачан. Его можно перенести на флешке.');
  };
  const openFile = (target) => {
    const label = h('input', { maxlength: 64, autocomplete: 'off', value: 'Флешка' });
    return dialog({ title: `Файл без кода: ${platform(target)}`, body: field('Название', label, 'Чтобы узнать файл в списке действующих.'), ok: 'Скачать', async submit() {
      if (!label.value.trim()) { label.focus(); throw new Error('Введите название файла.'); }
      try {
        await get(target, { kind: 'open', name: label.value.trim() });
      } catch (e) {
        // Приглашение могло появиться, а файл с ним пропасть.
        if (e.offline) throw new Error('Файл не дошёл. Если он появился в списке действующих, отзовите его и скачайте новый.');
        throw e;
      } finally { refresh('installers'); }
    } });
  };
  const ANDROID = 'aarch64-linux-android';
  const webUrl = (u) => (typeof u === 'string' && /^https?:\/\//.test(u) ? u : '');
  /** Прямая ссылка: телефон открывает скачанное из неё сам. */
  const apk = (href, kind) => h('a', { class: 'btn primary', href, 'aria-label': `Скачать приложение для Android, ${kind}` }, 'Скачать');
  const qrButton = (url, title, text) => {
    const b = button('QR-код', () => dialog({ title, ok: null, cancel: 'Закрыть', body: [h('p', null, 'Наведите камеру телефона и откройте ссылку. ', text), qrImage(url, 'QR-код со ссылкой на приложение') ?? h('p', { class: 'muted' }, 'Адрес слишком длинный для QR-кода.'), h('code', { class: 'url' }, clean(url))] }));
    b.setAttribute('aria-label', `${title}: показать QR-код`);
    return b;
  };
  const SYSTEMS = [['windows', 'Windows'], ['linux', 'Linux'], ['android', 'Android']];
  const HEADS = [['С кодом', 'Покажет код, а вы подтвердите его здесь.'], ['Без кода', 'Подключает сразу, удобно для флешки.']];
  const packages = () => h('a', { href: '#/packages' }, 'Модули');
  // Роли заданы явно: на телефоне таблица показана карточками, и без них она перестала бы быть таблицей.
  const cell = (i, ...kids) => h('td', { role: 'cell', 'data-label': HEADS[i][0] }, h('div', { class: 'row' }, kids));
  const systemRow = ([os, title], all, min, link) => {
    const own = all.filter((t) => osOf(t.target) === os);
    const ready = own.filter((t) => t.ready === true);
    const row = (hint, cells, cls) => h('tr', { role: 'row', class: cls }, h('th', { scope: 'row', role: 'rowheader' }, title, hint && h('span', { class: 'hint' }, hint)), cells);
    const wide = (...kids) => h('td', { role: 'cell', colspan: 2 }, kids);
    if (os === 'android') {
      const [open, code] = [webUrl(link.urls?.android), webUrl(link.android_code)];
      if (S.installers.android !== true || !open || !code) return row(null, wide('Приложения на сервере пока нет.'), 'soon');
      return row('пробная', [
        cell(0, apk(code, 'с кодом'), qrButton(code, 'Android с кодом', 'Приложение покажет код, подтвердите его в этом разделе.')),
        cell(1, link.enabled === true ? [apk(open, 'без кода'), qrButton(open, 'Android без кода', 'Поставьте приложение, откройте его, и телефон подключится сам.')]
          : [button('Скачать', () => openFile(ANDROID), 'primary'), h('span', { class: 'hint' }, 'QR-код появится, если включить ссылки ниже.')]),
      ]);
    }
    if (!own.length) return row(null, wide('Программы для этой системы на сервере ещё нет. Загрузите сборку агента в разделе «', packages(), '».'));
    if (!ready.length) return row(clean(own[0].version), wide(`Программа на сервере слишком старая, нужна ${min} или новее. Загрузите новую в разделе «`, packages(), '».'));
    const load = (kind, act) => ready.map((t) => {
      const b = button(ready.length > 1 ? `Скачать, ${platform(t.target).split(', ')[1]}` : 'Скачать', () => act(t.target), 'primary');
      b.setAttribute('aria-label', `${b.textContent}: ${platform(t.target)}, ${kind}`);
      return b;
    });
    return row(clean(ready[0].version), [cell(0, load('с кодом', (t) => get(t, { kind: 'code' }))), cell(1, load('без кода', openFile))]);
  };
  const HOWTO = {
    android: () => [h('ol', null, h('li', null, 'Откройте скачанный файл. Если телефон спросит, разрешите браузеру устанавливать приложения.'),
      h('li', null, 'Откройте Astward Remote: телефон подключится сам или покажет код.'),
      h('li', null, 'Нажмите в приложении «Батарея без ограничений», а на Xiaomi ещё «Автозапуск»: иначе ночью система его закроет.')),
    h('p', { class: 'muted' }, 'Старую версию удалять не нужно, новая ставится поверх.')],
    windows: () => [h('p', null, 'Откройте файл двойным щелчком. Windows может спросить дважды:'),
      h('ol', null, h('li', null, 'Синее окно «Windows защитила ваш компьютер»: «Подробнее», затем «Выполнить в любом случае».'), h('li', null, 'Жёлтое окно «Неизвестный издатель»: «Да».'))],
    linux: () => [h('p', null, 'Откройте терминал в папке с файлом и выполните:'), h('pre', { class: 'out' }, 'chmod +x astward-remote-setup\nsudo ./astward-remote-setup')],
  };
  const setLink = async (enabled) => {
    if (enabled) {
      await api('PUT', '/installers/link', { enabled });
      toast('Ссылки включены');
    } else {
      const old = check('Отозвать и уже скачанные по ним файлы');
      const ok = await dialog({ title: 'Выключить ссылки?', ok: 'Выключить', submit: () => api('PUT', '/installers/link', { enabled, revoke: old.box.checked }),
        body: [h('p', null, 'По ссылкам больше ничего не скачать. Подключённые компьютеры останутся.'), old.el, h('p', { class: 'hint' }, 'Без этой отметки скачанные файлы продолжат подключать новые компьютеры.')] });
      if (!ok) return;
      toast('Ссылки выключены');
    }
    await refresh('installers');
  };
  const linkText = h('p', { role: 'status' });
  const linkButton = button('', async () => {
    try { await setLink(S.installers?.link?.enabled !== true); } finally { setTimeout(() => { if (document.activeElement === document.body) linkButton.focus(); }); }
  });
  const linkList = h('ul', { class: 'links' });
  const copyRow = (url, title) => {
    const b = button('Скопировать', () => copy(url));
    b.setAttribute('aria-label', `Скопировать ссылку для ${title}`);
    return h('div', { class: 'row' }, h('code', { class: 'url' }, clean(url)), b);
  };
  const LINKS = { windows: 'для компьютеров с Windows', linux: 'для компьютеров и серверов с Linux', android: 'приложение для телефона. При выключенных ссылках тоже скачивается, но просит подтвердить код' };
  const drawLinks = (link, all) => fill(linkList, SYSTEMS.map(([os, title]) => {
    const url = typeof link.urls?.[os] === 'string' ? link.urls[os] : '';
    const ready = os === 'android' ? S.installers.android === true : all.some((t) => t.ready === true && osOf(t.target) === os);
    return url && h('li', null, h('p', null, h('strong', null, title), `, ${LINKS[os]}`, !ready && h('span', { class: 'muted' }, '. Не сработает, пока на сервере нет файла для этой системы')),
      copyRow(url, title));
  }));
  const linkRow = h('section', { class: 'card direct', hidden: true }, h('h2', null, 'Ссылки для прямого скачивания'),
    h('p', null, 'Чтобы быстро настроить компьютер или телефон, свой или знакомого. Откройте адрес на нём или отправьте в сообщении: сразу скачается файл без кода, вход и пароль не нужны. После запуска он сам появится в «Машинах».'),
    h('div', { class: 'switch' }, linkText, linkButton), linkList,
    h('p', { class: 'muted' }, 'Предупредите человека: вы получите полный доступ к его компьютеру. Закончили помогать, откройте страницу компьютера, «Сведения», и нажмите «Удалить агента».'));
  let mark = '';
  let filesMark = '';
  const draw = () => {
    const wait = stateOf('installers', 'Установщик появится, когда сервер обновится.');
    if (wait) { mark = filesMark = ''; codes.hidden = linkRow.hidden = true; fill(files); return void fill(body, wait); }
    const all = arr(S.installers.targets).filter((t) => isObj(t) && typeof t.target === 'string');
    const link = isObj(S.installers.link) ? S.installers.link : {};
    const next = JSON.stringify([all, S.installers.min_agent, S.installers.warning, S.installers.android, link]);
    // Без перемен не трогаем: иначе кнопка теряла бы фокус, а подсказка закрывалась сама.
    if (next !== mark) {
      mark = next;
      drawLinks(link, all);
      const opened = new Set([...body.querySelectorAll('details[open]')].map((d) => d.dataset.os));
      const usable = SYSTEMS.filter(([os]) => (os === 'android' ? S.installers.android === true : all.some((t) => t.ready === true && osOf(t.target) === os)));
      fill(body, S.installers.warning && h('div', { class: 'note warn' }, h('strong', null, 'Внимание: '), clean(S.installers.warning)),
        h('table', { class: 'setup', role: 'table', 'aria-label': 'Файлы для подключения компьютеров' },
          h('thead', { role: 'rowgroup' }, h('tr', { role: 'row' }, h('th', { scope: 'col', role: 'columnheader' }, 'Система'),
            HEADS.map(([t, hint]) => h('th', { scope: 'col', role: 'columnheader' }, t, ' ', h('span', { class: 'hint' }, hint))))),
          h('tbody', { role: 'rowgroup' }, SYSTEMS.map((s) => systemRow(s, all, clean(S.installers.min_agent), link)))),
        h('div', { class: 'note warn' }, 'Файл без кода подключает к вам любой компьютер, пока вы его не отзовёте. Файл с кодом потерять не страшно.'),
        usable.map(([os, title]) => h('details', { 'data-os': os, open: opened.has(os) }, h('summary', null, `Как запустить на ${title}`), h('div', { class: 'stack' }, HOWTO[os]()))));
    }
    linkRow.hidden = typeof link.enabled !== 'boolean';
    const about = link.enabled ? 'Ссылки включены. Адреса открыты всем: незнакомый компьютер в списке отключите на его странице. За час подключится не больше 10 новых.' : 'Ссылки сейчас выключены, файл по ним не скачать. Если включить, адреса будут открыты всем.';
    if (linkText.textContent !== about) linkText.textContent = about;
    linkButton.textContent = link.enabled ? 'Выключить ссылки' : 'Включить ссылки';
    codes.hidden = typeof S.installers.pairing !== 'boolean';
    if (!accepting.box.disabled) {
      accepting.box.checked = S.installers.pairing === true;
      const text = S.installers.pairing ? '' : 'Сейчас выключено: файлы с кодом никого не подключат, пока вы не включите снова. Файлы без кода и подключённые компьютеры работают как обычно.';
      if (off.textContent !== text) off.textContent = text;
    }
    drawFiles();
  };
  const drawFiles = () => {
    const all = invites();
    const next = JSON.stringify(all.map((x) => [x, invited(x).map((m) => [m.id, m.name])]));
    // Без перемен не трогаем: иначе свёрнутый список закрывался бы сам, а кнопка теряла фокус.
    if (next === filesMark) return;
    filesMark = next;
    const wasOpen = files.querySelector('details')?.open;
    const row = (x) => {
      const now = invited(x);
      return h('li', null, h('div', { class: 'row' },
        h('span', { class: 'grow' }, h('strong', null, bdi(x.name)), h('span', { class: 'muted' }, `${x.target === 'any' ? '' : ` ${platform(String(x.target))}.`} Создан `, timeEl(x.created_at), `, подключений: ${Number(x.used)}`)),
        !x.revoked && button('Отозвать', () => revokeFile(x), 'danger')),
      now.length > 0 && h('p', null, 'Компьютеры: ', names(now, true)));
    };
    const live = all.filter((x) => !x.revoked);
    const dead = all.filter((x) => x.revoked);
    fill(files, live.length > 0 && [h('h2', null, 'Действующие файлы без кода'), h('ul', { class: 'list' }, live.map(row))],
      dead.length > 0 && h('details', { open: wasOpen }, h('summary', null, `Отозванные файлы: ${dead.length}`), h('ul', { class: 'list' }, dead.map(row))));
  };
  const revokeFile = async (x) => {
    await refresh('machines');
    const now = invited(x);
    const ok = await confirmBox('Отозвать файл?', [h('p', null, 'Файл «', bdi(x.name), '» больше никого не подключит, вернуть его нельзя.'), isLink(x) && h('p', null, 'Ссылки для скачивания тоже выключатся.'),
      now.length > 0 ? [h('p', null, 'Этим файлом подключены и останутся подключёнными:'), h('ul', null, now.map((m) => h('li', null, bdi(m.name)))), h('p', null, 'Незнакомый компьютер отключите на его странице: «Сведения», затем «Отозвать доступ».')]
        : h('p', null, 'Компьютеров, подключённых этим файлом, сейчас в списке нет.')], 'Отозвать', () => revokeInvite(x.id));
    if (ok) { toast('Файл отозван'); refresh('installers'); }
  };
  on('machines', () => S.installers && drawFiles(), signal);
  on('installers', draw, signal);
  refresh('installers');
  draw();
  return { title: 'Установщик', el: [h('h1', { tabindex: -1 }, 'Установщик'),
    h('p', null, 'Один файл, чтобы подключить другой компьютер. Скачайте, перенесите на флешке и запустите. Модули поставятся сами.'), body, linkRow, pairingCards(signal), codes, files] };
}

// ---------- Каркас и переходы ----------

const NAV = [['machines', 'Машины'], ['approvals', 'Подтверждения'], ['tasks', 'Задачи'], ['install', 'Установщик'], ['llm', 'Ассистент'], ['scripts', 'Сценарии'], ['packages', 'Модули'], ['audit', 'Журнал']];
const VIEWS = { machines: machinesView, m: machineView, group: groupView, approvals: approvalsView, tasks: (c) => (/^\d+$/.test(c.params[0] ?? '') ? taskPage(c) : tasksView(c)), llm: llmView, scripts: scriptsView, install: installView, packages: packagesView, audit: auditView };

/** Число ждущих ответа. */
const waiting = (k) => (k === 'approvals' ? arr(S.approvals).length : k === 'install' ? arr(S.pairings).length : 0);
const counter = () => h('span', { class: 'count', hidden: true });
function drawCount(k, a) {
  const c = a.querySelector('.count');
  const n = waiting(k);
  c.hidden = !n;
  c.textContent = n;
  c.setAttribute('aria-label', `, ждут: ${n}`);
}

/** Компьютеры с отметкой «в сети» для бокового списка и меню. */
function computers(limit) {
  const el = h('ul', { class: 'quick' });
  let mark = '';
  const draw = () => {
    const now = current?.name === 'm' ? Number(current.params[0]) : 0;
    const all = arr(S.machines).slice(0, limit);
    const next = JSON.stringify([now, all.map((m) => [m.id, m.name, m.online])]);
    // Без перемен не трогаем: иначе в открытом меню терялся бы фокус.
    if (next === mark) return;
    mark = next;
    const focused = el.contains(document.activeElement) && document.activeElement.getAttribute('href');
    fill(el, all.map((m) => h('li', null, h('a', { href: `#/m/${m.id}`, 'aria-current': now === m.id ? 'page' : null }, h('span', { class: m.online ? 'dot on' : 'dot', role: 'img', 'aria-label': m.online ? 'в сети' : 'не в сети' }), bdi(m.name)))));
    if (focused) (el.querySelector(`[href="${focused}"]`) ?? el.closest('dialog')?.querySelector('.fab'))?.focus();
  };
  on('machines', draw);
  on('route', draw);
  draw();
  return el;
}

const narrow = matchMedia('(max-width: 899.98px)');

/** Меню узкого экрана: круглая кнопка внизу справа и окно, выезжающее от неё. */
function phoneMenu(item) {
  // В истории открытому меню отвечает своя запись: «назад» закрывает его, а не уводит со страницы.
  let entry = false;
  const list = h('div', { class: 'menu-list' }, h('nav', { 'aria-label': 'Компьютеры' }, computers()),
    // Снизу вверх: самые нужные разделы у большого пальца.
    h('nav', { 'aria-label': 'Разделы' }, NAV.map(([k, t]) => item(k, t)).reverse()));
  const shut = h('button', { type: 'button', class: 'fab shut', 'aria-label': 'Закрыть меню', onclick: () => box.close() });
  const box = h('dialog', { class: 'menu', id: 'menu', 'aria-label': 'Меню' }, list, h('div', { class: 'menu-end' }, button('Выйти', signOut, 'quiet'), themeButton(), shut));
  const open = h('button', { type: 'button', class: 'fab', 'aria-haspopup': 'dialog', 'aria-controls': 'menu', 'aria-expanded': 'false', onclick() {
    if (box.open) return;
    history.pushState(null, '');
    entry = true;
    box.showModal();
    open.setAttribute('aria-expanded', 'true');
    list.scrollTop = list.scrollHeight;
    shut.focus({ preventScroll: true });
  } }, counter());
  box.addEventListener('close', () => {
    open.setAttribute('aria-expanded', 'false');
    if (box.contains(toasts)) document.body.append(toasts);
    if (entry) { entry = false; history.back(); }
  });
  addEventListener('popstate', () => { entry = false; box.close(); });
  narrow.addEventListener('change', () => box.close());
  box.addEventListener('click', (e) => {
    const a = e.target.closest('a');
    if (a && !(e.ctrlKey || e.metaKey || e.shiftKey)) {
      e.preventDefault();
      // Переход занимает место записи меню, чтобы «назад» вело на прежнюю страницу.
      if (a.hash !== location.hash) { entry = false; location.replace(a.hash); }
      box.close();
    } else if (e.target === box && e.clientX < box.getBoundingClientRect().left) box.close();
  });
  let from = null;
  box.addEventListener('touchstart', (e) => { from = e.touches.length === 1 ? e.touches[0] : null; }, { passive: true });
  box.addEventListener('touchend', (e) => {
    const to = e.changedTouches[0];
    if (from && to.clientX - from.clientX > 60 && to.clientX - from.clientX > 2 * Math.abs(to.clientY - from.clientY)) box.close();
    from = null;
  }, { passive: true });
  const draw = () => {
    const n = waiting('approvals') + waiting('install');
    const c = open.querySelector('.count');
    c.hidden = !n;
    c.textContent = n > 99 ? '99+' : n;
    open.setAttribute('aria-label', n ? `Меню, ждут ответа: ${n}` : 'Меню');
  };
  on('approvals', draw);
  on('pairings', draw);
  draw();
  return [open, box];
}

/** Пока на экране клавиатура телефона, кнопка меню закрывала бы поле ввода. */
function watchKeyboard() {
  const view = window.visualViewport;
  if (!view) return;
  let width = 0;
  let full = 0;
  const check = () => {
    if (width !== innerWidth) { width = innerWidth; full = 0; }
    const height = view.height * view.scale;
    full = Math.max(full, height);
    const typing = document.activeElement?.matches('input, textarea') && height < full * 0.75;
    document.documentElement.classList.toggle('typing', Boolean(typing));
  };
  view.addEventListener('resize', check);
  addEventListener('focusin', check);
  addEventListener('focusout', () => setTimeout(check));
  check();
}

const main = h('main', { id: 'main' });
const banner = h('div', { class: 'banners' });
const strip = h('div', { class: 'strip', role: 'status', hidden: true });
const links = [];
let current = null;

function shell() {
  const item = (k, t, cls) => { const a = h('a', { href: `#/${k}`, class: cls }, t, counter()); links.push([k, a]); return a; };
  fill(document.getElementById('app'), h('a', { class: 'skip', href: '#main', onclick(e) { e.preventDefault(); main.querySelector('h1')?.focus(); } }, 'К содержимому'),
    h('aside', null, h('strong', { class: 'brand' }, 'Astward Remote'), h('nav', { 'aria-label': 'Разделы' }, NAV.map(([k, t]) => item(k, t))), computers(30), h('div', { class: 'row' }, button('Выйти', signOut, 'quiet'), themeButton())),
    h('div', { class: 'page' }, banner, main, strip),
    phoneMenu(item));
  watchKeyboard();
  document.body.append(toasts);
}

function drawChrome() {
  const n = waiting('approvals') + waiting('install');
  for (const [k, a] of links) {
    const here = current && (k === current.name || (k === 'machines' && ['m', 'group'].includes(current.name)));
    if (here) a.setAttribute('aria-current', 'page'); else a.removeAttribute('aria-current');
    drawCount(k, a);
  }
  const t = current?.view.title;
  document.title = `${n ? `(${n}) ` : ''}${typeof t === 'function' ? t() : t ?? ''} · Astward Remote`;
}

let bannerMark = '';
function drawBanner() {
  const grants = arr(S.grants).filter((g) => g.expires_at > nowS());
  const mark = JSON.stringify([link.state, link.live, grants, grants.map((x) => machineName(x.machine)), grants.map((g) => tokenName(g.token))]);
  if (mark === bannerMark) return;
  bannerMark = mark;
  fill(banner,
    link.state === 'down' && h('div', { class: 'banner bad', role: 'alert' }, h('span', { class: 'grow' }, 'Нет связи с сервером. На экране последние полученные данные, подключаемся снова.'), button('Повторить сейчас', () => { link.retry(); refresh('machines'); })),
    grants.map((g) => h('div', { class: 'banner warn' }, h('span', { class: 'grow' }, 'Разрешено всё до ', fmtTime.format(new Date(g.expires_at * 1000)), ': ', bdi(tokenName(g.token)), ' на ', bdi(machineName(g.machine))),
      button('Отозвать', async () => { await api('DELETE', `/approvals/grants/${g.token}/${g.machine}`); await refresh('approvals'); toast('Разрешение отозвано'); }))));
}

function drawStrip() {
  const busy = uploads.filter((u) => u.busy);
  const bad = uploads.filter((u) => u.bad);
  // На вкладке файлов той же машины подробности и так видны.
  const here = current?.name === 'm' && current.params[1] === 'files';
  strip.hidden = here || !(busy.length + bad.length);
  if (strip.hidden) return;
  const u = busy[0] ?? bad[0];
  fill(strip, h('span', { class: 'grow wrap' }, busy.length ? `Загрузка: ${count(busy.length, 'файл', 'файла', 'файлов')}. ` : 'Загрузка не удалась. ', clean(u.file.name), ': ', u.text, busy.length && u.file.size ? `, ${Math.floor((u.sent / u.file.size) * 100)} %` : ''),
    h('a', { class: 'btn', href: `#/m/${u.machine}/files` }, 'Показать'), !busy.length && button('Убрать', () => { for (const x of bad) uploads.splice(uploads.indexOf(x), 1); emit('uploads'); }, 'quiet'));
}

function route(first) {
  let parts;
  try { parts = location.hash.replace(/^#\/?/, '').split('/').map(decodeURIComponent); } catch { parts = []; }
  const name = Object.hasOwn(VIEWS, parts[0]) ? parts[0] : 'machines';
  const sameMachine = current?.name === 'm' && name === 'm' && current.params[0] === parts[1];
  current?.ac.abort(new DOMException('Прервано', 'AbortError'));
  const ac = new AbortController();
  current = { name, params: parts.slice(1), ac, view: { title: '' } };
  current.view = VIEWS[name]({ signal: ac.signal, params: current.params });
  fill(main, current.view.el);
  drawChrome();
  drawStrip();
  emit('route');
  if (!sameMachine) scrollTo(0, 0);
  // Переключение вкладок машины с клавиатуры не должно уводить фокус от вкладок.
  if (first === true) return;
  (sameMachine ? main.querySelector('.tabs [aria-current]') : main.querySelector('h1'))?.focus({ preventScroll: true });
}

async function boot() {
  on('approvals', () => { drawChrome(); drawBanner(); });
  on('pairings', drawChrome);
  // О сгоревшей заявке сервер может и не сообщить.
  setInterval(() => { if (arr(S.pairings).some((p) => p.expires_at < nowS())) refresh('pairings'); }, 5000);
  on('machines', () => { drawChrome(); drawBanner(); });
  on('tokens', drawBanner);
  on('link', drawBanner);
  on('uploads', drawStrip);
  setInterval(drawBanner, 5000);
  // Первый запрос заодно выясняет, есть ли вход: 401 покажет форму.
  await refresh('machines');
  signedIn = true;
  shell();
  addEventListener('hashchange', route);
  route(true);
  for (const kind of ['approvals', 'tokens', 'modules', 'pairings']) refresh(kind);
  link.retry();
  drawBanner();
}

boot();
