// A minimal FormData (string fields only).
//
// The available polyfills (formdata-polyfill, formdata-node) need Blob/File,
// which the sandbox doesn't have. This exists so code can build one and so
// `body instanceof FormData` checks — common in HTTP SDKs — don't throw a
// ReferenceError. Sending one as a fetch body is rejected in fetch.js. It must
// be defined before whatwg-fetch loads, which checks for FormData once.

class FormData {
  constructor() {
    this._list = [];
  }
  append(name, value) {
    this._list.push([String(name), String(value)]);
  }
  set(name, value) {
    this.delete(name);
    this.append(name, value);
  }
  get(name) {
    const hit = this._list.find(([k]) => k === String(name));
    return hit ? hit[1] : null;
  }
  getAll(name) {
    return this._list.filter(([k]) => k === String(name)).map(([, v]) => v);
  }
  has(name) {
    return this._list.some(([k]) => k === String(name));
  }
  delete(name) {
    this._list = this._list.filter(([k]) => k !== String(name));
  }
  forEach(fn, thisArg) {
    for (const [k, v] of this._list) fn.call(thisArg, v, k, this);
  }
  *entries() {
    for (const [k, v] of this._list) yield [k, v];
  }
  *keys() {
    for (const [k] of this._list) yield k;
  }
  *values() {
    for (const [, v] of this._list) yield v;
  }
  [Symbol.iterator]() {
    return this.entries();
  }
}

if (typeof globalThis.FormData === "undefined") globalThis.FormData = FormData;
