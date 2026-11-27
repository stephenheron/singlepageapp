// Intl.Segmenter (ECMA-402) over the host's UAX #29 segmentation
// (src/segment.rs). The only member of `Intl` here.
//
// Not bundled as code: the runtime build imports `*.lazy.js` files as text,
// and intl.js compiles this one the first time site code touches `Intl`. It
// is one expression, a function of the host call, returning the namespace.
//
// Segmentation is the same for every locale: a locale is checked,
// canonicalised and reported back by resolvedOptions(), and nothing more.
((host) => {
"use strict";

const hostSegment = host.segment;
const GRANULARITIES = ["grapheme", "word", "sentence"];
const MATCHERS = ["lookup", "best fit"];
const DEFAULT_LOCALE = "en";

// A language tag's shape (BCP 47 langtag, loosely): a language subtag, then
// subtags of 1 to 8 letters or digits.
const TAG = /^(?:[a-z]{2,3}|[a-z]{5,8})(?:-[a-z0-9]{1,8})*$/i;

// The case ECMA-402 reports: language lower, script Title, region UPPER,
// everything from the first singleton (an extension) on lower.
function canonicalTag(tag) {
  const parts = tag.toLowerCase().split("-");
  for (let i = 1; i < parts.length; i++) {
    const p = parts[i];
    if (p.length === 1) break;
    if (p.length === 4 && /^[a-z]+$/.test(p)) parts[i] = p[0].toUpperCase() + p.slice(1);
    else if (p.length === 2 && /^[a-z]+$/.test(p)) parts[i] = p.toUpperCase();
  }
  return parts.join("-");
}

// CanonicalizeLocaleList.
function localeList(locales) {
  if (locales === undefined) return [];
  if (locales === null) throw new TypeError("Intl.Segmenter: locales must be a string or an array of strings");
  const list = typeof locales === "string" ? [locales] : Array.from(Object(locales));
  const seen = [];
  for (const tag of list) {
    if (typeof tag !== "string" && (typeof tag !== "object" || tag === null)) throw new TypeError("Intl.Segmenter: a locale must be a string");
    const s = `${tag}`;
    if (!TAG.test(s)) throw new RangeError(`Incorrect locale information provided: ${s}`);
    const canonical = canonicalTag(s);
    if (!seen.includes(canonical)) seen.push(canonical);
  }
  return seen;
}

// GetOptionsObject and GetOption for a string option.
function optionsObject(options) {
  if (options === undefined) return Object.create(null);
  if (options === null || (typeof options !== "object" && typeof options !== "function")) throw new TypeError("Intl.Segmenter: options must be an object");
  return options;
}
function option(options, name, allowed, fallback) {
  const value = options[name];
  if (value === undefined) return fallback;
  const s = `${value}`;
  if (!allowed.includes(s)) throw new RangeError(`Value ${s} out of range for Intl.Segmenter options property ${name}`);
  return s;
}

class Segmenter {
  #locale;
  #granularity;

  constructor(locales = undefined, options = undefined) {
    const requested = localeList(locales);
    const opts = optionsObject(options);
    option(opts, "localeMatcher", MATCHERS, "best fit");
    this.#granularity = option(opts, "granularity", GRANULARITIES, "grapheme");
    this.#locale = requested.length ? requested[0] : DEFAULT_LOCALE;
  }

  static supportedLocalesOf(locales, options = undefined) {
    const requested = localeList(locales);
    option(optionsObject(options), "localeMatcher", MATCHERS, "best fit");
    return requested;
  }

  resolvedOptions() {
    return { locale: this.#locale, granularity: this.#granularity };
  }

  segment(string) {
    this.#locale; // a TypeError unless `this` is a Segmenter
    return new Segments(`${string}`, this.#granularity);
  }
}

// One segment() result. The host segments the text the first time it is
// iterated or asked for a segment.
class Segments {
  #input;
  #granularity;
  #ends = null;
  #wordLike = null;

  constructor(input, granularity) {
    this.#input = input;
    this.#granularity = granularity;
  }

  #load() {
    if (this.#ends === null) {
      // A lone surrogate is one code unit and so is the U+FFFD it becomes, so
      // the host's indices fit the original string.
      const [ends, wordLike] = hostSegment(this.#input.toWellFormed(), this.#granularity);
      this.#ends = ends;
      this.#wordLike = wordLike;
    }
    return this.#ends;
  }

  // Segment number `i` as the data object the standard describes.
  #data(i) {
    const ends = this.#ends;
    const index = i === 0 ? 0 : ends[i - 1];
    const result = { segment: this.#input.slice(index, ends[i]), index, input: this.#input };
    if (this.#wordLike !== null) result.isWordLike = this.#wordLike[i];
    return result;
  }

  containing(index = undefined) {
    const ends = this.#load();
    let n = Math.trunc(Number(index));
    if (Number.isNaN(n)) n = 0;
    if (n < 0 || n >= this.#input.length) return undefined;
    // The first segment that ends after `n`.
    let lo = 0;
    let hi = ends.length - 1;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (ends[mid] > n) hi = mid;
      else lo = mid + 1;
    }
    return this.#data(lo);
  }

  [Symbol.iterator]() {
    const count = this.#load().length;
    let i = 0;
    const iterator = Object.create(SegmentIteratorPrototype);
    iterator.next = () => (i < count ? { value: this.#data(i++), done: false } : { value: undefined, done: true });
    return iterator;
  }
}

const SegmentIteratorPrototype = Object.create(Iterator.prototype);
Object.defineProperty(SegmentIteratorPrototype, Symbol.toStringTag, { value: "Segmenter String Iterator", configurable: true });
Object.defineProperty(Segmenter.prototype, Symbol.toStringTag, { value: "Intl.Segmenter", configurable: true });
Object.defineProperty(Segmenter, "name", { value: "Segmenter", configurable: true });

const Intl = {};
Object.defineProperty(Intl, "Segmenter", { value: Segmenter, writable: true, configurable: true, enumerable: false });
Object.defineProperty(Intl, Symbol.toStringTag, { value: "Intl", configurable: true });
return Intl;
})
