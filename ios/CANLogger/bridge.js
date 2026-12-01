// Injected into the web app at document start (main frame only).
//
// 1. navigator.bluetooth: the subset of Web Bluetooth the app uses, backed by
//    CoreBluetooth through the "ble" message handler (BLEBridge.swift).
// 2. fetch() to http:// addresses (the logger) goes through the app's own
//    scheme, canlog://app/__logger/<host>/<path>, which AppScheme.swift
//    forwards with URLSession: same origin, so no CORS or mixed content.
(() => {
  'use strict';
  const native = window.webkit.messageHandlers;

  // page errors and console.warn/error go to the device log (Console.app, subsystem
  // io.github.e-teamunipi.canlogger), handy when Web Inspector is not at hand
  const log = (level, args) => {
    try { native.log.postMessage(level + ': ' + args.map(a => a instanceof Error ? `${a.message}\n${a.stack}` : typeof a === 'string' ? a : JSON.stringify(a)).join(' ')); } catch {}
  };
  for (const level of ['warn', 'error']) {
    const orig = console[level].bind(console);
    console[level] = (...a) => { log(level, a); orig(...a); };
  }
  addEventListener('error', e => log('uncaught', [e.error ?? `${e.message} (${e.filename}:${e.lineno})`]));
  addEventListener('unhandledrejection', e => log('unhandled rejection', [e.reason]));

  // ---------------------------------------------------------------- errors

  /** Native errors are "Name: message"; give them the DOMException name. */
  const toError = e => {
    const s = String(e?.message ?? e);
    const m = /^(\w+Error): ([\s\S]*)$/.exec(s);
    return m ? new DOMException(m[2], m[1]) : new DOMException(s, 'NetworkError');
  };
  const call = async (op, args = {}) => {
    try {
      return await native.ble.postMessage({ op, ...args });
    } catch (e) {
      throw toError(e);
    }
  };

  // ---------------------------------------------------------------- bytes

  const b64 = buf => {
    const u8 = buf instanceof ArrayBuffer ? new Uint8Array(buf) : new Uint8Array(buf.buffer, buf.byteOffset, buf.byteLength);
    let s = '';
    for (let i = 0; i < u8.length; i += 0x8000) s += String.fromCharCode(...u8.subarray(i, i + 0x8000));
    return btoa(s);
  };
  const unb64 = s => {
    const bin = atob(s ?? '');
    const u8 = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) u8[i] = bin.charCodeAt(i);
    return new DataView(u8.buffer);
  };

  /** Web Bluetooth accepts 16/32-bit numbers and full UUID strings. */
  const uuid = u => {
    if (typeof u === 'number') return u.toString(16).padStart(u > 0xffff ? 8 : 4, '0');
    return String(u).toLowerCase();
  };

  // ---------------------------------------------------------------- objects

  const devices = new Map();
  const chars = new Map();
  const key = (id, service, char) => `${id}|${service}|${char}`;

  class BluetoothRemoteGATTCharacteristic extends EventTarget {
    constructor(service, info) {
      super();
      this.service = service;
      this.uuid = info.uuid;
      this.properties = Object.freeze({ ...info.properties });
      this.value = null;
      chars.set(key(service.device.id, service.uuid, info.uuid), this);
    }
    get #ref() { return { id: this.service.device.id, service: this.service.uuid, char: this.uuid }; }
    async readValue() {
      this.value = unb64(await call('read', this.#ref));
      return this.value;
    }
    #write(buf, withResponse) { return call('write', { ...this.#ref, value: b64(buf), withResponse }).then(() => undefined); }
    writeValue(buf) { return this.#write(buf, this.properties.write || !this.properties.writeWithoutResponse); }
    writeValueWithResponse(buf) { return this.#write(buf, true); }
    writeValueWithoutResponse(buf) { return this.#write(buf, false); }
    async startNotifications() { await call('notify', { ...this.#ref, on: true }); return this; }
    async stopNotifications() { await call('notify', { ...this.#ref, on: false }); return this; }
  }

  class BluetoothRemoteGATTService {
    constructor(device, uuid) {
      this.device = device;
      this.uuid = uuid;
      this.isPrimary = true;
      this.chars = new Map();
    }
    async getCharacteristic(u) {
      const info = await call('characteristic', { id: this.device.id, service: this.uuid, char: uuid(u) });
      let c = this.chars.get(info.uuid);
      if (!c) this.chars.set(info.uuid, (c = new BluetoothRemoteGATTCharacteristic(this, info)));
      return c;
    }
    async getCharacteristics() {
      const list = await call('characteristics', { id: this.device.id, service: this.uuid });
      return list.map(info => {
        let c = this.chars.get(info.uuid);
        if (!c) this.chars.set(info.uuid, (c = new BluetoothRemoteGATTCharacteristic(this, info)));
        return c;
      });
    }
  }

  class BluetoothRemoteGATTServer {
    constructor(device) {
      this.device = device;
      this.connected = false;
    }
    async connect() {
      await call('connect', { id: this.device.id });
      this.connected = true;
      return this;
    }
    disconnect() {
      if (!this.connected) return;
      this.connected = false;
      call('disconnect', { id: this.device.id }).catch(() => {});
      this.device.dispatchEvent(new Event('gattserverdisconnected'));
    }
    async getPrimaryService(u) {
      const id = await call('service', { id: this.device.id, service: uuid(u) });
      return new BluetoothRemoteGATTService(this.device, id);
    }
    async getPrimaryServices() {
      const ids = await call('services', { id: this.device.id });
      return ids.map(u => new BluetoothRemoteGATTService(this.device, u));
    }
  }

  class BluetoothDevice extends EventTarget {
    constructor(id, name) {
      super();
      this.id = id;
      this.name = name;
      this.gatt = new BluetoothRemoteGATTServer(this);
    }
  }

  const normFilters = f => (f ?? []).map(x => ({
    services: (x.services ?? []).map(uuid),
    name: x.name ?? null,
    namePrefix: x.namePrefix ?? null,
  }));

  const bluetooth = {
    getAvailability: () => call('availability'),
    async requestDevice(opts = {}) {
      const { id, name } = await call('requestDevice', {
        filters: normFilters(opts.filters),
        acceptAllDevices: !!opts.acceptAllDevices,
      });
      let d = devices.get(id);
      if (!d) devices.set(id, (d = new BluetoothDevice(id, name)));
      d.name = name;
      return d;
    },
  };
  Object.defineProperty(navigator, 'bluetooth', { value: bluetooth, configurable: true });

  // events from native: {type: 'disconnected'|'value', id, reason, service, char, value}
  window.__canlogBLE = ev => {
    const d = devices.get(ev.id);
    if (!d) return;
    if (ev.type === 'disconnected') {
      if (!d.gatt.connected) return;
      d.gatt.connected = false;
      // non-standard: why CoreBluetooth dropped the link (logger.js shows it)
      d.dispatchEvent(Object.assign(new Event('gattserverdisconnected'), { reason: ev.reason || undefined }));
    } else if (ev.type === 'value') {
      const c = chars.get(key(ev.id, ev.service, ev.char));
      if (!c) return;
      c.value = unb64(ev.value);
      c.dispatchEvent(new Event('characteristicvaluechanged'));
    }
  };

  // ---------------------------------------------------------------- fetch

  const origFetch = window.fetch.bind(window);
  const proxied = url => {
    const u = new URL(url, location.href);
    if (u.protocol !== 'http:') return null;
    return `${location.origin}/__logger/${u.host}${u.pathname}${u.search}`;
  };

  window.fetch = async (input, init = {}) => {
    const url = input instanceof Request ? input.url : String(input);
    const target = proxied(url);
    if (!target) return origFetch(input, init);
    const method = (init.method ?? (input instanceof Request ? input.method : 'GET')).toUpperCase();
    const headers = new Headers(init.headers ?? (input instanceof Request ? input.headers : undefined));
    // request bodies do not reliably reach a WKURLSchemeHandler: carry them in a header
    if (init.body != null) {
      const body = typeof init.body === 'string' ? new TextEncoder().encode(init.body) : new Uint8Array(await new Response(init.body).arrayBuffer());
      headers.set('x-canlog-body', b64(body));
    }
    return origFetch(target, { method, headers, signal: init.signal, cache: 'no-store' });
  };
})();
