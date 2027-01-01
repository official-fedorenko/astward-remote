// Живой экран: разбор потока и ввод по docs/screen.md, раздел 4.

const LIMIT = 2 * 1024 * 1024;
const SIDE = 1920;
const SIDE_FULL = 4096;
const RETRY_MS = 60000;
const AVC = 'avc1.42E02A';
// Реже, чем принимает модуль (раз в секунду): сеть может сблизить две просьбы.
const KEY_MS = 1200;
const STUCK_MS = 2000;
const NO_KEY_MS = 5000;
const QUEUE = 64;
const AREAS = 64;

// ---------- Записи ----------

/** Режет ленту байтов на записи; границы кусков ничего не значат. Первый байт записи — вид. */
export class Records {
  head = new Uint8Array(4);
  body = null;
  got = 0;

  push(data) {
    const out = [];
    for (let i = 0; i < data.length;) {
      const into = this.body ?? this.head;
      const part = data.subarray(i, i + into.length - this.got);
      into.set(part, this.got);
      this.got += part.length;
      i += part.length;
      if (this.got < into.length) break;
      this.got = 0;
      if (this.body) {
        out.push(this.body);
        this.body = null;
      } else {
        const size = new DataView(this.head.buffer).getUint32(0, true);
        if (!size || size > LIMIT) throw new Error('неверная длина записи');
        this.body = new Uint8Array(size);
      }
    }
    return out;
  }
}

/** Незнакомый вид — `null`, слишком короткая запись — ошибка. */
export function parse(b) {
  const v = new DataView(b.buffer, b.byteOffset, b.byteLength);
  const u16 = (at) => v.getUint16(at, true);
  const u32 = (at) => v.getUint32(at, true);
  switch (b[0]) {
    case 1: return { ...JSON.parse(new TextDecoder().decode(b.subarray(1))), kind: 'hello' };
    case 2: return { kind: 'frame', no: u32(1), width: u16(9), height: u16(11), whole: (b[13] & 1) !== 0, video: (b[13] & 2) !== 0, tiles: u16(14) };
    case 3: return { kind: 'tile', no: u32(1), x: u16(5), y: u16(7), width: u16(9), height: u16(11), jpeg: b.subarray(13) };
    case 4: {
      if (u16(6) > AREAS) throw new Error('слишком много областей');
      const areas = [];
      const end = 8 + u16(6) * 8;
      for (let at = 8; at < end; at += 8) areas.push({ x: u16(at), y: u16(at + 2), width: u16(at + 4), height: u16(at + 6) });
      return { kind: 'video', no: u32(1), key: (b[5] & 1) !== 0, areas, data: b.subarray(end) };
    }
    case 5: {
      const s = { kind: 'shape', width: u16(1), height: u16(3), x: u16(5), y: u16(7), rgba: b.subarray(9) };
      if (s.width > 128 || s.height > 128 || s.rgba.length !== s.width * s.height * 4) throw new Error('неверный курсор');
      return s;
    }
    case 6: return { kind: 'cursor', x: u16(1), y: u16(3) };
    case 7: return { kind: 'state', state: v.getUint8(1) };
    default: return null;
  }
}

/** Запись к модулю: числа парами [размер в байтах, значение] или готовые байты. */
function record(kind, ...fields) {
  const size = fields.reduce((n, f) => n + (f instanceof Uint8Array ? f.length : f[0]), 0);
  const b = new Uint8Array(5 + size);
  const v = new DataView(b.buffer);
  v.setUint32(0, 1 + size, true);
  b[4] = kind;
  let at = 5;
  for (const f of fields) {
    if (f instanceof Uint8Array) { b.set(f, at); at += f.length; continue; }
    if (f[0] === 1) v.setUint8(at, f[1]); else if (f[0] === 2) v.setUint16(at, f[1], true); else v.setUint32(at, f[1], true);
    at += f[0];
  }
  return b;
}

export const to = {
  ack: (no) => record(1, [4, no]),
  move: (p) => record(2, [2, p.x], [2, p.y]),
  button: (n, down, p) => record(3, [1, n], [1, down ? 1 : 0], [2, p.x], [2, p.y]),
  wheel: (dx, dy, p) => record(4, [2, dx], [2, dy], [2, p.x], [2, p.y]),
  key: (vk, down) => record(5, [2, vk], [1, down ? 1 : 0]),
  text: (bytes) => record(6, bytes),
  release: () => record(7),
  select: (display, side) => record(8, [1, display], [2, side]),
  pause: (on) => record(9, [1, on ? 1 : 0]),
  video: (on) => record(10, [1, on ? 1 : 0]),
};

/** Что просить у модуля. WebCodecs нет вовсе без HTTPS и в части браузеров. */
export async function codecs() {
  try {
    if ((await VideoDecoder.isConfigSupported({ codec: AVC, optimizeForLatency: true })).supported) return 'h264,jpeg';
  } catch { /* остаётся JPEG */ }
  return 'jpeg';
}

/** Точка картинки в долях монитора. */
export const unit = (x, size) => Math.floor(((2 * Math.min(size - 1, Math.max(0, Math.floor(x))) + 1) * 65536) / (2 * size));

/** Текст кусками до 4096 байт, не разрывая знаков. */
export function textParts(text) {
  const parts = [];
  let part = '';
  let size = 0;
  for (const c of text) {
    const n = new TextEncoder().encode(c).length;
    if (size + n > 4096) { parts.push(part); part = ''; size = 0; }
    part += c;
    size += n;
  }
  if (part) parts.push(part);
  return parts.map((p) => new TextEncoder().encode(p));
}

// ---------- Клавиши ----------

const CTRL = 0x11;
const ALT = 0x12;
const WIN = 0x5b;
const ENTER = 0x0d;
const BACKSPACE = 0x08;
const VK = {
  ControlLeft: CTRL, ControlRight: CTRL, ShiftLeft: 0x10, ShiftRight: 0x10, AltLeft: ALT, AltRight: ALT, MetaLeft: WIN, MetaRight: WIN,
  Enter: ENTER, NumpadEnter: ENTER, Escape: 0x1b, Tab: 0x09, Space: 0x20, Backspace: BACKSPACE, Delete: 0x2e, Insert: 0x2d,
  Home: 0x24, End: 0x23, PageUp: 0x21, PageDown: 0x22, ArrowLeft: 0x25, ArrowUp: 0x26, ArrowRight: 0x27, ArrowDown: 0x28,
  ContextMenu: 0x5d, PrintScreen: 0x2c, CapsLock: 0x14,
  Minus: 0xbd, Equal: 0xbb, BracketLeft: 0xdb, BracketRight: 0xdd, Semicolon: 0xba, Quote: 0xde, Backquote: 0xc0, Backslash: 0xdc,
  Comma: 0xbc, Period: 0xbe, Slash: 0xbf, NumpadAdd: 0xbb, NumpadSubtract: 0xbd,
};

/** Код Windows по месту клавиши: Ctrl+C работает в любой раскладке. */
export function vkOf(code, key) {
  let m;
  if ((m = /^Key([A-Z])$/.exec(code))) return m[1].charCodeAt(0);
  if ((m = /^F(\d+)$/.exec(code)) && m[1] >= 1 && m[1] <= 24) return 0x6f + Number(m[1]);
  // Цифровой блок без NumLock — это стрелки и Home, так его и называет `key`.
  if (code.startsWith('Numpad') && Object.hasOwn(VK, key)) return VK[key];
  if ((m = /^(?:Digit|Numpad)(\d)$/.exec(code))) return 0x30 + Number(m[1]);
  return Object.hasOwn(VK, code) ? VK[code] : null;
}

const RU = 'йцукенгшщзхъфывапролджэячсмитьбюё';
const EN = 'qwertyuiop[]asdfghjkl;\'zxcvbnm,.`';
const SIGNS = { '-': 0xbd, '=': 0xbb, '+': 0xbb, '[': 0xdb, ']': 0xdd, ';': 0xba, "'": 0xde, '`': 0xc0, ',': 0xbc, '.': 0xbe, '/': 0xbf, ' ': 0x20 };

/** Код для знака с клавиатуры телефона: места клавиши она не сообщает. */
export function vkOfChar(c) {
  c = c.toLowerCase();
  const ru = RU.indexOf(c);
  if (ru >= 0) c = EN[ru];
  return /^[a-z0-9]$/.test(c) ? c.toUpperCase().charCodeAt(0) : SIGNS[c] ?? null;
}

/** Что изменилось в скрытом поле: автозамена телефона переписывает уже набранное слово. */
export function typed(before, after) {
  const a = [...before];
  const b = [...after];
  let same = 0;
  while (same < a.length && same < b.length && a[same] === b[same]) same++;
  return { back: a.length - same, text: b.slice(same).join('') };
}

// ---------- Страница ----------

const STATES = {
  1: 'Экран заблокирован. Войти можно только на самом компьютере.',
  2: 'Windows на том компьютере просит разрешение администратора. Ответить можно только на нём самом.',
  3: 'Открыто окно программы с правами администратора: щелчки и клавиши до него не дойдут. Остальные окна работают.',
};
const FINAL = ['ok', 'error', 'cancelled', 'timeout', 'lost', 'expired', 'denied'];
const coarse = matchMedia('(pointer: coarse)');

export function screenView({ machine, api, create, wsUrl, h, button, toast, explain, reason, signal }) {
  let ws = null;
  let task = null;
  let turn = 0;
  let live = false;
  let control = false;
  let lostAt = 0;
  let tries = 0;
  let timer = 0;
  let display = 0;
  let side = SIDE;
  let state = 0;
  let picture = null;
  // Сбои видео считаются на всю страницу: после второго и новые задачи просят только JPEG.
  let failures = 0;
  const known = codecs();
  const phone = machine.phone === true;

  const canvas = h('canvas', { width: 1, height: 1, 'aria-hidden': 'true' });
  const paint = canvas.getContext('2d', { alpha: false });
  const pointer = h('canvas', { class: 'pointer', width: 1, height: 1, hidden: true, 'aria-hidden': 'true' });
  const field = h('textarea', { class: 'typing-field', tabindex: -1, autocomplete: 'off', autocapitalize: 'off', autocorrect: 'off', spellcheck: 'false', 'aria-label': 'Текст для другого компьютера' });
  const veilText = h('p');
  const veilActs = h('div', { class: 'row' });
  const veil = h('div', { class: 'veil' }, veilText, veilActs);
  const hint = h('p', { class: 'muted hint', id: 'screen-hint' });
  const stage = h('div', { class: 'stage', tabindex: 0, role: 'application', 'aria-label': `Экран: ${machine.name}`, 'aria-describedby': 'screen-hint' }, canvas, pointer, field, veil);
  const spoken = h('p', { class: 'sr', role: 'status' });
  const warn = h('p', { class: 'note warn', hidden: true });

  // ---------- Связь ----------

  const send = (b) => {
    if (!live || ws?.readyState !== 1) return;
    const f = new Uint8Array(b.length + 1);
    f.set(b, 1);
    ws.send(f);
  };

  const cancel = (id) => api('DELETE', `/tasks/${id}`).catch(() => {});

  function drop() {
    const old = ws;
    ws = null;
    live = false;
    clearTimeout(timer);
    picture?.stop();
    old?.close();
  }

  /** Новая задача заменяет прежнюю: смотреть и управлять — разные действия. */
  async function start(wanted) {
    const mine = ++turn;
    if (!task) say('Подключаемся…');
    const args = { max_side: side, codecs: failures > 1 ? 'jpeg' : await known };
    if (display) args.display = display;
    let r;
    try {
      r = await create({ machine: machine.id, module: 'screen', action: wanted ? 'control' : 'view', args, timeout_ms: null });
    } catch (e) {
      if (mine !== turn || signal.aborted) return;
      // Прежний показ ещё идёт, закрывать его незачем.
      if (task) toast(explain(e), true); else ended(explain(e));
      return;
    }
    if (mine !== turn || signal.aborted) return void cancel(r.id);
    const old = task;
    release();
    drop();
    if (old) cancel(old);
    task = r.id;
    control = wanted;
    lostAt = Date.now();
    tries = 0;
    if (FINAL.includes(r.state)) return ask();
    say(wanted ? 'Включаем управление…' : 'Подключаемся…');
    connect();
  }

  function connect() {
    const mine = (ws = new WebSocket(wsUrl(`/tasks/${task}/stream`)));
    ws.binaryType = 'arraybuffer';
    let records = null;
    const { feed } = (picture = frames(mine));
    ws.onmessage = (e) => {
      if (ws !== mine) return;
      if (typeof e.data === 'string') {
        let m = null;
        try { m = JSON.parse(e.data); } catch { /* не JSON */ }
        if (m?.t === 'live') {
          records = new Records();
          live = true;
          lostAt = 0;
          tries = 0;
          if (document.hidden) send(to.pause(true));
        } else if (m?.t === 'done') finish(m);
        return;
      }
      const data = new Uint8Array(e.data);
      if (data[0] !== 4 || !records) return;
      try {
        for (const b of records.push(data.subarray(1))) { const r = parse(b); if (r) feed(r); }
      } catch {
        cancel(task);
        ended('Картинка пришла повреждённой, показ остановлен.');
      }
    };
    ws.onclose = (e) => {
      if (ws !== mine) return;
      ws = null;
      live = false;
      picture.stop();
      lostAt ||= Date.now();
      // 4001: экран забрало другое окно, спорить с ним нельзя.
      if (e.code === 4001 || Date.now() - lostAt > RETRY_MS) return void ask();
      say('Связь оборвалась, подключаемся снова…');
      timer = setTimeout(ask, Math.min(5000, 400 * 2 ** tries++), true);
    };
  }

  /** Чем кончилось, знает только сама задача. */
  async function ask(again) {
    const id = task;
    let t;
    try { t = await api('GET', `/tasks/${id}`, null, { signal }); } catch (e) {
      if (signal.aborted || id !== task) return;
      if (!e.offline || Date.now() - lostAt > RETRY_MS) return ended(explain(e));
      timer = setTimeout(ask, 3000, again);
      return;
    }
    if (id !== task || ws) return;
    if (FINAL.includes(t.state)) return finish(t);
    if (again) return connect();
    say('Экран открыт в другом окне панели.', button('Показать здесь', () => { say('Подключаемся…'); lostAt = Date.now(); connect(); }, 'primary'));
  }

  async function finish(m) {
    const id = task;
    const t = m.error || m.state ? m : await api('GET', `/tasks/${id}`).catch(() => null);
    if (id !== task) return;
    ended(t?.error ? reason(t) : t?.state === 'lost' ? 'Связь с машиной оборвалась.' : 'Показ экрана закончен.');
  }

  function ended(text) {
    release();
    drop();
    task = null;
    control = false;
    say(text, button('Показать экран', () => start(false), 'primary'));
  }

  // ---------- Картинка ----------

  /** Собирает кадры одного подключения и рисует их по порядку: плитки JPEG вперемешку с видео. */
  function frames(mine) {
    let frame = null;
    const queue = [];
    let tick = 0;
    let spare = 0;

    function free(f) {
      if (!f) return;
      f.dead = true;
      for (const t of f.bitmaps) t.bitmap.close();
      f.image?.close();
    }

    // Запасной таймер: без видимой вкладки кадров экрана у браузера нет, а подтверждать надо.
    function plan() {
      if (tick || !queue[0]?.ready) return;
      tick = requestAnimationFrame(show);
      spare = setTimeout(show, 100);
    }
    function unplan() {
      cancelAnimationFrame(tick);
      clearTimeout(spare);
      tick = 0;
    }

    function show() {
      unplan();
      let no = null;
      let drawn = false;
      while (queue[0]?.ready) {
        const f = queue.shift();
        no = f.no;
        try { drawn = (f.areas ? drawVideo(f) : drawTiles(f)) || drawn; } catch { if (f.areas) fail(); }
        free(f);
      }
      if (no === null) return;
      send(to.ack(no));
      if (drawn && !shown) { shown = true; say(''); }
    }

    function resize({ width, height }) {
      if (canvas.width === width && canvas.height === height) return false;
      Object.assign(canvas, { width, height });
      layout();
      return true;
    }

    function drawTiles(f) {
      if (resize(f) || f.whole) debt = [];
      for (const t of f.bitmaps) paint.drawImage(t.bitmap, t.x, t.y);
      return true;
    }

    // ---------- Видео ----------

    let avc = null;
    let decoder = null;
    // Области пропущенных кадров: их дорисует следующий кадр видео, в нём картинка целиком.
    let debt = [];
    // С какого времени ждём картинку: от декодера, а без него — ключевой кадр от модуля.
    let since = 0;
    let asked = -KEY_MS;
    let wanted = false;
    let guard = 0;
    let looked = 0;

    function owe(f) {
      const covers = (a, b) => a.x <= b.x && a.y <= b.y && a.x + a.width >= b.x + b.width && a.y + a.height >= b.y + b.height;
      for (const a of f.areas) if (!debt.some((b) => covers(b, a))) debt = [...debt.filter((b) => !covers(a, b)), a];
      if (debt.length > 8 * AREAS) debt = [{ x: 0, y: 0, width: f.width, height: f.height }];
    }

    function drawVideo(f) {
      owe(f);
      const next = queue[0];
      // Следующий кадр уже готов и закроет эти же места: рисовать оба за один кадр экрана незачем.
      if (!f.image || (next?.ready && next.image && next.width === f.width && next.height === f.height)) return false;
      if (resize(f)) debt = [{ x: 0, y: 0, width: f.width, height: f.height }];
      for (const a of debt) {
        // Картинка дополнена до чётной, лишнее рисовать нельзя.
        const [w, h_] = [Math.min(a.width, f.width - a.x), Math.min(a.height, f.height - a.y)];
        if (w > 0 && h_ > 0) paint.drawImage(f.image, a.x, a.y, w, h_, a.x, a.y, w, h_);
      }
      debt = [];
      return true;
    }

    function skip(f) { f.ready = true; plan(); }

    function closeDecoder() {
      const old = decoder;
      decoder = null;
      since = 0;
      wanted = false;
      if (old && old.state !== 'closed') old.close();
    }

    function open() {
      closeDecoder();
      const d = (decoder = new VideoDecoder({
        output: (image) => { if (d === decoder) got(image); else image.close(); },
        error: (e) => { if (d === decoder) fail(e); },
      }));
      d.configure({ codec: avc, optimizeForLatency: true });
    }

    function decode(f, r) {
      if (!avc || failures > 1) return skip(f);
      if (!decoder && !r.key) { skip(f); return askKey(); }
      try {
        if (!decoder) open();
        expect();
        decoder.decode(new EncodedVideoChunk({ type: r.key ? 'key' : 'delta', timestamp: r.no, data: r.data }));
      } catch (e) { fail(e); }
    }

    function got(image) {
      const at = queue.findIndex((f) => f.areas && !f.ready && f.no === image.timestamp);
      if (at < 0) return image.close();
      const f = queue[at];
      if (image.displayWidth < f.width || image.displayHeight < f.height) { image.close(); return fail(); }
      f.image = image;
      // Порядок в потоке прямой: раньше этого декодер уже ничего не отдаст.
      for (const old of queue.slice(0, at + 1)) if (old.areas) old.ready = true;
      since = queue.some((q) => q.areas && !q.ready) ? performance.now() : 0;
      plan();
    }

    /** Один раз — новый декодер с ключевого кадра, при повторе только JPEG. */
    function fail(e) {
      closeDecoder();
      const lost = queue.filter((f) => f.areas && !f.ready);
      lost.forEach(skip);
      // Браузер отбирает простаивающий декодер у вкладки в фоне: это не поломка.
      if (e?.name === 'QuotaExceededError' && (document.hidden || !lost.length)) return void (lost.length && askKey());
      if (++failures > 1) send(to.video(false)); else askKey();
    }

    function askKey() {
      wanted = true;
      expect();
      flushKey();
    }
    function flushKey() {
      const now = performance.now();
      if (!wanted || now - asked < KEY_MS) return;
      wanted = false;
      asked = now;
      send(to.video(true));
    }

    function expect() {
      since ||= performance.now();
      if (guard) return;
      looked = performance.now();
      guard = setInterval(check, 250);
    }
    function check() {
      const now = performance.now();
      // После сна компьютера и в фоне часы ушли вперёд, а декодер работать не мог.
      // При блокировке и запросе UAC модуль кадров не шлёт.
      const slept = document.hidden || state === 1 || state === 2 || now - looked > 1500;
      looked = now;
      if (!since) { clearInterval(guard); guard = 0; return; }
      if (slept) since = now;
      else if (decoder && now - since > STUCK_MS) fail();
      else if (!decoder && now - since > NO_KEY_MS) {
        // Ключевого кадра так и нет: новый декодер тут не поможет.
        failures = 1;
        fail();
      } else flushKey();
    }

    // ---------- Записи ----------

    function begin(r) {
      if (!r.width || !r.height || r.width > SIDE_FULL || r.height > SIDE_FULL || (r.video && r.tiles)) throw new Error('неверный кадр');
      // Модуль держит не больше шести неподтверждённых.
      if (queue.length >= QUEUE) throw new Error('слишком много кадров');
      free(frame);
      frame = { ...r, left: r.video ? 1 : r.tiles, jobs: [], bitmaps: [], areas: null, image: null, ready: false, dead: false };
    }

    function tile(f, r) {
      f.jobs.push(createImageBitmap(new Blob([r.jpeg], { type: 'image/jpeg' })).then((bitmap) => {
        if (f.dead) bitmap.close(); else f.bitmaps.push({ bitmap, x: r.x, y: r.y });
      }, () => {}));
    }

    /** Всё, что было до нового `hello`, уже не нужно: за ним идёт кадр целиком. */
    function reset() {
      free(frame);
      frame = null;
      closeDecoder();
      unplan();
      debt = [];
      const last = queue.at(-1);
      queue.splice(0).forEach(free);
      return last;
    }

    function feed(r) {
      if (r.kind === 'hello') {
        const last = reset();
        if (last) send(to.ack(last.no));
        avc = r.codec === 'h264' ? String(r.avc ?? AVC) : null;
        if (avc && failures > 1) send(to.video(false));
        return hello(r);
      }
      if (r.kind === 'shape') return shape(r);
      if (r.kind === 'cursor') { remote = r.x === 65535 && r.y === 65535 ? null : r; return place(); }
      if (r.kind === 'state') { state = r.state; return say(''); }
      if (r.kind === 'frame') begin(r);
      else {
        if (frame?.no !== r.no || frame.video !== (r.kind === 'video')) throw new Error('чужая часть кадра');
        frame.left--;
        if (r.kind === 'tile') tile(frame, r); else frame.areas = r.areas;
      }
      if (frame.left) return;
      const f = frame;
      frame = null;
      queue.push(f);
      if (f.areas) decode(f, r);
      else Promise.all(f.jobs).then(() => skip(f));
    }

    return { feed, stop() { reset(); clearInterval(guard); guard = 0; } };
  }

  let shown = false;
  function hello(r) {
    shown = false;
    control = r.control === true;
    const all = (Array.isArray(r.displays) ? r.displays : []).filter((d) => d && Number.isInteger(d.display) && d.display > 0 && d.display < 256);
    display = Number.isInteger(r.display) ? r.display : 0;
    monitors.replaceChildren(...all.map((d, i) => h('option', { value: d.display }, `Монитор ${i + 1}${d.primary ? ', основной' : ''}`)));
    monitors.value = display;
    monitors.hidden = all.length < 2;
    big = Math.max(0, ...all.filter((d) => d.display === display).flatMap((d) => [Number(d.width) || 0, Number(d.height) || 0]));
  }

  // Масштаб: `fit` вписывает картинку, иначе `z` точек страницы на точку картинки.
  let fit = true;
  let big = 0;
  let z = 1;
  let ox = 0;
  let oy = 0;
  const fitted = () => Math.min(stage.clientWidth / canvas.width, stage.clientHeight / canvas.height);
  const inside = (o, room, size) => (size <= room ? (room - size) / 2 : Math.min(0, Math.max(room - size, o)));

  function layout() {
    if (!stage.clientWidth) return;
    if (fit) z = fitted();
    const [w, h_] = [canvas.width * z, canvas.height * z];
    ox = inside(ox, stage.clientWidth, w);
    oy = inside(oy, stage.clientHeight, h_);
    canvas.style.width = `${w}px`;
    canvas.style.height = `${h_}px`;
    canvas.style.transform = `translate(${ox}px, ${oy}px)`;
    place();
  }

  function zoom(next, p) {
    next = Math.min(4, next);
    const wasFit = fit;
    fit = next <= fitted() * 1.02;
    ox = p.x - ((p.x - ox) / z) * next;
    oy = p.y - ((p.y - oy) / z) * next;
    z = next;
    layout();
    if (fit !== wasFit) tools();
  }

  function setFit(on) {
    fit = on;
    if (!on) z = coarse.matches ? 1 : 1 / devicePixelRatio;
    const want = on ? SIDE : SIDE_FULL;
    // Крупный монитор приходит уменьшенным: для настоящего размера просим его целиком.
    if (want !== side) { side = want; if (big > SIDE) send(to.select(display, side)); }
    layout();
    tools();
  }

  // ---------- Курсор ----------

  let remote = null;
  let own = null;
  let hot = [0, 0];
  let hover = false;
  let cursorUrl = null;

  function shape(s) {
    hot = [s.x, s.y];
    Object.assign(pointer, { width: s.width || 1, height: s.height || 1 });
    pointer.classList.toggle('none', !s.width);
    if (!s.width || !s.height) { stage.style.cursor = ''; return place(); }
    pointer.getContext('2d').putImageData(new ImageData(new Uint8ClampedArray(s.rgba), s.width, s.height), 0, 0);
    pointer.toBlob((blob) => {
      if (!blob || signal.aborted) return;
      const old = cursorUrl;
      cursorUrl = URL.createObjectURL(blob);
      looks();
      if (old) URL.revokeObjectURL(old);
    });
    place();
  }

  /** Под мышью форму чужого курсора принимает свой: так он не отстаёт. */
  function looks() {
    stage.style.cursor = control && live && cursorUrl && !pointer.classList.contains('none') ? `url("${cursorUrl}") ${hot[0]} ${hot[1]}, default` : '';
  }

  function place() {
    const at = own ?? remote;
    // На телефоне точка касания видна, даже если курсор на том компьютере спрятан.
    pointer.hidden = !at || !shown || (control && hover) || (pointer.classList.contains('none') && !own);
    if (pointer.hidden) return;
    const none = pointer.classList.contains('none');
    const x = ox + (at.x / 65536) * canvas.width * z - (none ? 7 : hot[0]);
    const y = oy + (at.y / 65536) * canvas.height * z - (none ? 7 : hot[1]);
    pointer.style.transform = `translate(${x}px, ${y}px)`;
  }

  // ---------- Мышь и касания ----------

  const active = () => control && live && shown && state !== 1 && state !== 2;
  const at = (e) => { const r = stage.getBoundingClientRect(); return { x: e.clientX - r.left - stage.clientLeft, y: e.clientY - r.top - stage.clientTop }; };
  const units = (p) => ({ x: unit((p.x - ox) / z, canvas.width), y: unit((p.y - oy) / z, canvas.height) });
  const over = (p) => p.x >= ox && p.y >= oy && p.x < ox + canvas.width * z && p.y < oy + canvas.height * z;

  let waiting = null;
  let turned = { dx: 0, dy: 0 };
  let drawing = 0;
  /** Движение и колесо — не чаще раза на кадр экрана. */
  const later = (p) => { waiting = p; drawing ||= requestAnimationFrame(flush); };
  function flush() {
    cancelAnimationFrame(drawing);
    drawing = 0;
    const p = waiting;
    waiting = null;
    if (!p || !active()) { turned = { dx: 0, dy: 0 }; return; }
    const dx = Math.trunc(turned.dx);
    const dy = Math.trunc(turned.dy);
    turned = { dx: turned.dx - dx, dy: turned.dy - dy };
    const cut = (n) => Math.max(-32768, Math.min(32767, n));
    send(dx || dy ? to.wheel(cut(dx), cut(dy), units(p)) : to.move(units(p)));
  }
  function press(n, down, p) {
    if (waiting) flush();
    if (active()) send(to.button(n, down, units(p)));
  }

  // Что нажато на мыши и что из этого отправлено: нажатие мимо картинки не считается.
  let raw = 0;
  let buttons = 0;
  function mouse(e) {
    const p = at(e);
    hover = e.type !== 'pointerleave';
    own = null;
    if (!fit && hover) {
      // Картинка больше окна сдвигается вслед за мышью: полосы прокрутки не нужны.
      const part = (v, room) => Math.min(1, Math.max(0, (v / room - 0.05) / 0.9));
      ox = (stage.clientWidth - canvas.width * z) * part(p.x, stage.clientWidth);
      oy = (stage.clientHeight - canvas.height * z) * part(p.y, stage.clientHeight);
      layout();
    } else place();
    if (e.type === 'pointerdown') {
      stage.focus({ preventScroll: true });
      stage.setPointerCapture(e.pointerId);
    }
    const was = raw;
    raw = e.buttons;
    if (!active()) { buttons = 0; return; }
    let changed = false;
    // Номер бита в `buttons` как раз на единицу меньше номера кнопки в протоколе.
    for (let n = 1; n <= 5; n++) {
      const bit = 1 << (n - 1);
      const down = (raw & ~was & bit) !== 0 && over(p);
      if (!down && !(buttons & ~raw & bit)) continue;
      buttons ^= bit;
      press(n, down, p);
      changed = true;
    }
    if (!changed && hover && (over(p) || buttons)) later(p);
  }

  const fingers = new Map();
  let one = null;
  let two = null;
  let last = null;
  let dragging = false;

  const pair = () => {
    const [a, b] = [...fingers.values()];
    return { x: (a.x + b.x) / 2, y: (a.y + b.y) / 2, gap: Math.hypot(a.x - b.x, a.y - b.y) };
  };
  const point = (p) => { own = units(p); place(); };

  function endOne() {
    clearTimeout(one?.hold);
    clearInterval(one?.edge);
    if (one?.drag) { press(1, false, one.now); setDrag(false); }
    one = null;
  }

  function touch(e) {
    e.preventDefault();
    const p = at(e);
    hover = false;
    if (e.type === 'pointerdown') {
      stage.setPointerCapture(e.pointerId);
      fingers.set(e.pointerId, p);
      if (fingers.size === 1) {
        // Второе касание рядом с первым — двойной щелчок: точка должна совпасть.
        const near = last && e.timeStamp - last.time < 400 && Math.hypot(p.x - last.p.x, p.y - last.p.y) < 30;
        const from = near ? last.p : p;
        const mine = (one = { from, now: p, moved: false, ox, oy });
        if (phone && active() && over(p)) {
          // Телефон сам отличит касание, долгое и смахивание: ему нужен весь путь пальца.
          mine.raw = true;
          point(p);
          return press(1, true, p);
        }
        if (active() && over(from) && !dragging) {
          one.hold = setTimeout(() => {
            if (one !== mine || mine.moved) return;
            mine.done = true;
            point(from);
            press(2, true, from);
            press(2, false, from);
            navigator.vibrate?.(15);
          }, 550);
        }
      } else if (fingers.size === 2) {
        // Второй палец отменяет начатое касание: это прокрутка или масштаб.
        if (one?.raw) { waiting = null; send(to.release()); }
        endOne();
        two = { ...pair(), mode: null };
      }
      return;
    }
    if (!fingers.has(e.pointerId)) return;
    if (e.type === 'pointermove') {
      fingers.set(e.pointerId, p);
      if (fingers.size === 2 && two) return pinch();
      if (one) slide(p);
      return;
    }
    fingers.delete(e.pointerId);
    if (one?.raw) {
      if (e.type === 'pointerup') { if (!waiting) waiting = p; press(1, false, p); } else { waiting = null; send(to.release()); }
      endOne();
    } else if (one) {
      const { from, moved, done } = one;
      const tap = e.type === 'pointerup' && !moved && !done && active() && over(from);
      endOne();
      if (tap) {
        point(from);
        press(1, true, from);
        press(1, false, from);
        last = { p: from, time: e.timeStamp };
      }
    }
    if (!fingers.size) two = null;
  }

  function slide(p) {
    if (one.done) return;
    if (one.raw) { point(p); return later(p); }
    if (!one.moved) {
      if (Math.hypot(p.x - one.from.x, p.y - one.from.y) < 10) return;
      one.moved = true;
      clearTimeout(one.hold);
      if (active() && dragging && over(one.from)) { one.drag = true; press(1, true, one.from); }
      if (active() && !fit) one.edge = setInterval(edge, 16);
    }
    if (!active()) {
      ox = one.ox + p.x - one.from.x;
      oy = one.oy + p.y - one.from.y;
      return layout();
    }
    one.now = p;
    point(p);
    later(p);
  }

  /** Палец у края увеличенной картинки сдвигает её. */
  function edge() {
    const push = (v, room) => (v < 36 ? 8 : v > room - 36 ? -8 : 0);
    const [x, y] = [ox, oy];
    ox += push(one.now.x, stage.clientWidth);
    oy += push(one.now.y, stage.clientHeight);
    layout();
    if (ox === x && oy === y) return;
    point(one.now);
    later(one.now);
  }

  function pinch() {
    const n = pair();
    const [dx, dy] = [n.x - two.x, n.y - two.y];
    if (!two.mode) {
      if (Math.abs(n.gap - two.gap) > 24) two.mode = 'zoom';
      else if (Math.hypot(dx, dy) > 12) two.mode = active() ? 'scroll' : 'zoom';
      else return;
    }
    if (two.mode === 'zoom') {
      ox += dx;
      oy += dy;
      zoom((z * n.gap) / Math.max(1, two.gap), n);
    } else {
      // Содержимое идёт за пальцами, как на самом телефоне.
      turned.dx -= dx * 3;
      turned.dy -= dy * 3;
      later(n);
    }
    Object.assign(two, n);
  }

  const onpointer = (e) => {
    const finger = e.pointerType === 'touch';
    // Картинка могла на миг пропасть, пока палец отпускали: забытый палец сделал бы следующий вторым.
    if (finger && e.type === 'pointerdown' && e.isPrimary) { endOne(); fingers.clear(); two = null; }
    if (shown || (finger && fingers.has(e.pointerId))) (finger ? touch : mouse)(e);
  };
  for (const kind of ['pointerdown', 'pointermove', 'pointerup', 'pointercancel']) stage.addEventListener(kind, onpointer);
  stage.addEventListener('pointerleave', (e) => { if (e.pointerType !== 'touch' && !buttons) mouse(e); });
  // Иначе средняя кнопка включила бы прокрутку, а боковые увели бы со страницы.
  for (const kind of ['mousedown', 'mouseup', 'contextmenu', 'auxclick']) stage.addEventListener(kind, (e) => { if (active() && !veil.contains(e.target)) e.preventDefault(); });
  stage.addEventListener('wheel', (e) => {
    if (!active()) return;
    e.preventDefault();
    const k = [1.2, 40, 960][e.deltaMode] ?? 1.2;
    turned.dx += e.deltaX * k;
    turned.dy += e.deltaY * k;
    later(at(e));
  }, { passive: false });

  // ---------- Клавиатура ----------

  const held = new Set();
  const sticky = new Map();
  const key = (vk, down) => { if (active()) { if (waiting) flush(); send(to.key(vk, down)); } };

  /** Нажать и отпустить вместе с зажатыми на экране Ctrl, Alt, Win. */
  function tap(vk) {
    const mods = [...sticky.keys()].filter((m) => sticky.get(m).getAttribute('aria-pressed') === 'true');
    for (const m of mods) key(m, true);
    key(vk, true);
    key(vk, false);
    for (const m of mods.reverse()) key(m, false);
    unstick();
  }
  const stuck = () => [...sticky.values()].some((b) => b.getAttribute('aria-pressed') === 'true');
  const unstick = () => { for (const b of sticky.values()) b.setAttribute('aria-pressed', 'false'); };

  function write(text) {
    for (const part of text.split(/(\n)/)) {
      if (part === '\n') tap(ENTER);
      else if (stuck() && part) {
        const [c, ...rest] = part;
        const vk = vkOfChar(c);
        if (vk) { tap(vk); write(rest.join('')); } else { unstick(); write(part); }
      } else if (active()) for (const b of textParts(part)) send(to.text(b));
    }
  }

  function release() {
    held.clear();
    buttons = 0;
    waiting = null;
    turned = { dx: 0, dy: 0 };
    if (control) send(to.release());
  }

  function onkeydown(e) {
    if (veil.contains(e.target)) return;
    if (e.ctrlKey && e.altKey && e.code === 'Home') {
      e.preventDefault();
      release();
      return modeBtn.focus();
    }
    if (!active() || e.isComposing || e.keyCode === 229 || e.key === 'Dead') return;
    const altgr = e.getModifierState('AltGraph');
    if (e.key === 'AltGraph') {
      // Windows шлёт перед AltGr лишний Ctrl.
      e.preventDefault();
      if (held.delete(CTRL)) key(CTRL, false);
      return;
    }
    const printable = [...e.key].length === 1 && (altgr || !(e.ctrlKey || e.altKey || e.metaKey));
    if (e.target === field && (printable || e.key === 'Enter' || e.key === 'Backspace')) return;
    if (printable) { e.preventDefault(); return write(e.key); }
    const vk = vkOf(e.code, e.key);
    if (!vk) return;
    e.preventDefault();
    held.add(vk);
    key(vk, true);
  }

  function onkeyup(e) {
    // Пока зажат Cmd, macOS не сообщает об отпускании других клавиш.
    const up = e.key === 'Meta' ? [...held] : [vkOf(e.code, e.key)];
    for (const vk of up) if (held.delete(vk)) key(vk, false);
  }
  stage.addEventListener('keydown', onkeydown);
  stage.addEventListener('keyup', onkeyup);
  stage.addEventListener('focusout', release);

  // Запас пустых строк: на пустом поле телефон о стирании не сообщает.
  const SEED = '\n'.repeat(16);
  let before = SEED;
  const seed = () => { field.value = before = SEED; field.setSelectionRange(SEED.length, SEED.length); };
  field.addEventListener('focus', seed);
  field.addEventListener('blur', () => { field.value = ''; keyboard.setAttribute('aria-pressed', 'false'); });
  field.addEventListener('input', (e) => {
    const { back, text } = typed(before, field.value);
    before = field.value;
    for (let i = 0; i < back; i++) tap(BACKSPACE);
    write(text);
    if (!e.isComposing && (before.length > 200 || before.length < 8 || text.includes('\n'))) seed();
  });

  // ---------- Кнопки ----------

  // Нажатие кнопки не должно прятать клавиатуру телефона.
  const calm = { onpointerdown: (e) => e.preventDefault(), onmousedown: (e) => e.preventDefault() };
  const plain = (text, act, props) => h('button', { type: 'button', ...calm, ...props, onclick: act }, text);
  const toggle = (vk, text) => {
    const b = plain(text, () => {
      const on = b.getAttribute('aria-pressed') === 'true';
      // Второе нажатие — нажать саму клавишу: так Win открывает «Пуск».
      if (on) { unstick(); tap(vk); } else b.setAttribute('aria-pressed', 'true');
      draw();
    }, { 'aria-pressed': 'false' });
    sticky.set(vk, b);
    return b;
  };
  const keyboard = plain('Клавиатура', () => {
    if (document.activeElement === field) field.blur();
    else { field.focus({ preventScroll: true }); keyboard.setAttribute('aria-pressed', 'true'); }
  }, { 'aria-pressed': 'false', class: 'wide' });
  const dragBtn = plain('Тащить', () => setDrag(!dragging), { 'aria-pressed': 'false', class: 'wide' });
  function setDrag(on) { dragging = on; dragBtn.setAttribute('aria-pressed', String(on)); draw(); }
  // У телефона свои кнопки; коды разбирает crates/android/src/touch.rs.
  const keys = phone ? h('div', { class: 'keys phone', hidden: true, role: 'group', 'aria-label': 'Кнопки телефона' }, coarse.matches && keyboard,
    [[0xa6, 'Назад'], [0xac, 'Домой'], [0x7c, 'Недавние'], [0x7d, 'Шторка'], [0x7e, 'Разбудить'], [0x7f, 'Погасить']].map(([vk, t]) => plain(t, () => tap(vk)))) : h('div', { class: 'keys', hidden: true, role: 'group', 'aria-label': 'Клавиши' }, keyboard, dragBtn,
    toggle(CTRL, 'Ctrl'), toggle(ALT, 'Alt'), toggle(WIN, 'Win'), plain('Esc', () => { tap(0x1b); draw(); }), plain('Tab', () => { tap(0x09); draw(); }));

  const modeBtn = button('Управлять', () => start(!control), 'primary');
  const monitors = h('select', { 'aria-label': 'Монитор', hidden: true, onchange() { display = Number(monitors.value); send(to.select(display, side)); } });
  const zoomBtn = button('', () => setFit(!fit));
  const fullBtn = button('', () => setFull(!el.classList.contains('full')));
  const closeBtn = button('Закрыть', () => { const id = task; turn++; ended('Показ экрана закончен.'); return id && cancel(id); }, 'quiet');
  const bar = h('div', { class: 'row screen-bar' }, modeBtn, fullBtn, zoomBtn, monitors, closeBtn);
  const el = h('div', { class: 'screen' }, bar, warn, stage, keys, hint, spoken);

  async function setFull(on) {
    el.classList.toggle('full', on);
    document.documentElement.classList.toggle('no-scroll', on);
    if (on) {
      // На iPhone настоящего полного экрана нет, хватает окна поверх страницы.
      await el.requestFullscreen?.({ navigationUI: 'hide' }).catch(() => {});
      // В полном экране браузер отдаёт и Esc, Alt+Tab, Win.
      if (document.fullscreenElement) navigator.keyboard?.lock?.().catch(() => {});
    } else if (document.fullscreenElement) {
      navigator.keyboard?.unlock?.();
      await document.exitFullscreen().catch(() => {});
    }
    layout();
    tools();
  }
  document.addEventListener('fullscreenchange', () => { if (!document.fullscreenElement && el.classList.contains('full')) setFull(false); }, { signal });

  function tools() {
    zoomBtn.textContent = fit ? 'Крупно' : 'Целиком';
    fullBtn.textContent = el.classList.contains('full') ? 'Свернуть' : 'Во весь экран';
    closeBtn.hidden = !task || el.classList.contains('full');
  }

  function draw() {
    modeBtn.textContent = control ? 'Только смотреть' : 'Управлять';
    modeBtn.classList.toggle('primary', !control);
    for (const b of [modeBtn, zoomBtn]) b.hidden = !task;
    tools();
    monitors.disabled = !live;
    stage.classList.toggle('control', active());
    keys.hidden = !control;
    looks();
    const mods = [...sticky.values()].filter((b) => b.getAttribute('aria-pressed') === 'true').map((b) => b.textContent);
    hint.textContent = !active() ? ''
      : mods.length ? `${mods.join('+')} ждёт следующую клавишу. Нажмите ещё раз, чтобы нажать только ${mods.at(-1)}.`
      : phone ? coarse.matches ? 'Касайтесь картинки как самого телефона. Два пальца — прокрутка, развести их — крупнее.'
        : 'Щелчок — касание, правая кнопка — долгое касание, колесо — прокрутка, с нажатой кнопкой можно тянуть и смахивать. Печатать можно с клавиатуры, когда на телефоне открыто поле. Esc — «Назад».'
      : dragging ? 'Проведите пальцем: предмет под ним потянется следом.'
      : coarse.matches ? 'Касание — щелчок, долгое касание — правая кнопка. Два пальца — прокрутка, развести их — крупнее.'
      : 'Щёлкните по картинке, и клавиатура будет работать на том компьютере. Вернуться к кнопкам: Ctrl+Alt+Home.';
  }

  /** Пустой текст: показ идёт, сказать может только состояние экрана. */
  function say(text, ...acts) {
    const blocked = !text && (state === 1 || state === 2);
    if (text) { shown = false; state = 0; } else if (!shown && !blocked) return draw();
    const words = text || (blocked ? STATES[state] : '');
    veil.hidden = !words;
    veilText.textContent = words;
    veilActs.replaceChildren(...acts);
    warn.hidden = state !== 3 || !control;
    warn.textContent = warn.hidden ? '' : STATES[3];
    spoken.textContent = words || warn.textContent || (control ? 'Управление включено.' : 'Экран показан.');
    if (blocked) release();
    place();
    draw();
  }

  // ---------- Жизнь страницы ----------

  document.addEventListener('visibilitychange', () => {
    if (document.hidden) release();
    send(to.pause(document.hidden));
  }, { signal });
  addEventListener('blur', release, { signal });
  const watch = new ResizeObserver(() => layout());
  watch.observe(stage);
  // iPhone кладёт клавиатуру поверх страницы, а не сжимает её.
  const seen = window.visualViewport;
  const fitKeyboard = () => { el.style.setProperty('--seen', `${seen.height}px`); el.style.setProperty('--top', `${seen.offsetTop}px`); };
  for (const kind of ['resize', 'scroll']) seen?.addEventListener(kind, fitKeyboard, { signal });
  if (seen) fitKeyboard();
  signal.addEventListener('abort', () => {
    turn++;
    setFull(false);
    endOne();
    release();
    drop();
    if (task) cancel(task);
    cancelAnimationFrame(drawing);
    watch.disconnect();
    if (cursorUrl) URL.revokeObjectURL(cursorUrl);
  });

  tools();
  if (machine.online) start(false); else ended('Машина не в сети.');
  return { title: 'Экран', el };
}
