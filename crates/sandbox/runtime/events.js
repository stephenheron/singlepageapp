// Event and EventTarget (the DOM Standard). There is no tree here, so an
// event is only ever dispatched at its target: capture listeners first, then
// the others, in the order they were added.
import { defineGlobal, idlClass, needArgs, str } from "./webidl.js";

const NONE = 0, CAPTURING_PHASE = 1, AT_TARGET = 2, BUBBLING_PHASE = 3;

// Event state EventTarget needs (set in Event's static block).
let eventState;

class Event {
  #type;
  #bubbles;
  #cancelable;
  #composed;
  #timeStamp = performance.now();
  #target = null;
  #currentTarget = null;
  #phase = NONE;
  #stop = false;
  #stopImmediate = false;
  #canceled = false;
  #inPassive = false;
  #dispatching = false;

  static {
    eventState = {
      begin(e, target) {
        e.#dispatching = true;
        e.#target = target;
        e.#currentTarget = target;
        e.#phase = AT_TARGET;
      },
      end(e) {
        e.#dispatching = false;
        e.#currentTarget = null;
        e.#phase = NONE;
        e.#stop = false;
        e.#stopImmediate = false;
        return !e.#canceled;
      },
      dispatching: (e) => e.#dispatching,
      stoppedImmediately: (e) => e.#stopImmediate,
      setPassive(e, passive) {
        e.#inPassive = passive;
      },
    };
  }

  constructor(type, eventInitDict = undefined) {
    needArgs(arguments.length, 1, "Event");
    this.#type = str(type);
    const init = eventInitDict ?? {};
    if (typeof init !== "object" && typeof init !== "function") throw new TypeError("Event: eventInitDict must be an object");
    this.#bubbles = Boolean(init.bubbles);
    this.#cancelable = Boolean(init.cancelable);
    this.#composed = Boolean(init.composed);
    // [LegacyUnforgeable]: an own, non-configurable attribute.
    Object.defineProperty(this, "isTrusted", { get: isTrusted, enumerable: true });
  }

  get type() {
    return this.#type;
  }
  get target() {
    return this.#target;
  }
  get srcElement() {
    return this.#target;
  }
  get currentTarget() {
    return this.#currentTarget;
  }
  composedPath() {
    return this.#currentTarget === null ? [] : [this.#currentTarget];
  }
  get eventPhase() {
    return this.#phase;
  }
  stopPropagation() {
    this.#stop = true;
  }
  get cancelBubble() {
    return this.#stop;
  }
  set cancelBubble(v) {
    if (v) this.#stop = true;
  }
  stopImmediatePropagation() {
    this.#stop = true;
    this.#stopImmediate = true;
  }
  get bubbles() {
    return this.#bubbles;
  }
  get cancelable() {
    return this.#cancelable;
  }
  get returnValue() {
    return !this.#canceled;
  }
  set returnValue(v) {
    if (!v) this.#cancel();
  }
  preventDefault() {
    this.#cancel();
  }
  #cancel() {
    if (this.#cancelable && !this.#inPassive) this.#canceled = true;
  }
  get defaultPrevented() {
    return this.#canceled;
  }
  get composed() {
    return this.#composed;
  }
  get timeStamp() {
    return this.#timeStamp;
  }
  initEvent(type, bubbles = false, cancelable = false) {
    needArgs(arguments.length, 1, "Event.initEvent");
    if (this.#dispatching) return;
    this.#type = str(type);
    this.#bubbles = Boolean(bubbles);
    this.#cancelable = Boolean(cancelable);
    this.#stop = false;
    this.#stopImmediate = false;
    this.#canceled = false;
    this.#target = null;
  }
}
const isTrusted = Object.getOwnPropertyDescriptor({ get isTrusted() { return false; } }, "isTrusted").get;
idlClass(Event, "Event");
for (const [name, value] of Object.entries({ NONE, CAPTURING_PHASE, AT_TARGET, BUBBLING_PHASE })) {
  const d = { value, enumerable: true };
  Object.defineProperty(Event, name, d);
  Object.defineProperty(Event.prototype, name, d);
}

// CustomEvent: an Event carrying `detail`.
class CustomEvent extends Event {
  #detail;

  constructor(type, eventInitDict = undefined) {
    needArgs(arguments.length, 1, "CustomEvent");
    super(type, eventInitDict);
    const detail = eventInitDict == null ? undefined : eventInitDict.detail;
    this.#detail = detail === undefined ? null : detail;
  }

  get detail() {
    return this.#detail;
  }

  initCustomEvent(type, bubbles = false, cancelable = false, detail = null) {
    needArgs(arguments.length, 1, "CustomEvent.initCustomEvent");
    if (eventState.dispatching(this)) return;
    this.initEvent(type, bubbles, cancelable);
    this.#detail = detail;
  }
}
idlClass(CustomEvent, "CustomEvent");

// How addEventListener recognises an AbortSignal and runs a step when one
// aborts (abort.js provides them).
let signals = { is: () => false, onAbort: () => {} };
export function useAbortSignals(s) {
  signals = s;
}

const flatten = (options) => Boolean(typeof options === "object" && options !== null ? options.capture : options);

class EventTarget {
  #listeners = new Map(); // type -> [{ callback, capture, once, passive, removed }]

  addEventListener(type, callback, options = undefined) {
    needArgs(arguments.length, 2, "EventTarget.addEventListener");
    type = str(type);
    if (callback === null || callback === undefined) return;
    if (typeof callback !== "function" && typeof callback !== "object") {
      throw new TypeError("EventTarget.addEventListener: the listener must be a function or an object");
    }
    let capture = false, once = false, passive = false, signal;
    if (typeof options === "object" && options !== null) {
      capture = Boolean(options.capture);
      once = Boolean(options.once);
      passive = Boolean(options.passive);
      signal = options.signal;
      if (signal !== undefined && !signals.is(signal)) throw new TypeError("EventTarget.addEventListener: signal must be an AbortSignal");
    } else {
      capture = Boolean(options);
    }
    if (signal && signal.aborted) return;
    let list = this.#listeners.get(type);
    if (!list) this.#listeners.set(type, (list = []));
    if (list.some((l) => l.callback === callback && l.capture === capture)) return;
    const listener = { callback, capture, once, passive, removed: false };
    list.push(listener);
    if (signal) signals.onAbort(signal, () => this.#remove(type, listener));
  }

  removeEventListener(type, callback, options = undefined) {
    needArgs(arguments.length, 2, "EventTarget.removeEventListener");
    type = str(type);
    const capture = flatten(options);
    const list = this.#listeners.get(type);
    const hit = list && list.find((l) => l.callback === callback && l.capture === capture);
    if (hit) this.#remove(type, hit);
  }

  #remove(type, listener) {
    listener.removed = true;
    const list = this.#listeners.get(type);
    if (!list) return;
    const i = list.indexOf(listener);
    if (i !== -1) list.splice(i, 1);
    if (!list.length) this.#listeners.delete(type);
  }

  dispatchEvent(event) {
    needArgs(arguments.length, 1, "EventTarget.dispatchEvent");
    if (!(event instanceof Event)) throw new TypeError("EventTarget.dispatchEvent: the argument must be an Event");
    if (eventState.dispatching(event)) throw new DOMException("The event is already being dispatched", "InvalidStateError");
    eventState.begin(event, this);
    let notCanceled;
    try {
      const list = this.#listeners.get(event.type);
      if (list) {
        const snapshot = [...list];
        for (const phaseCapture of [true, false]) {
          for (const l of snapshot) {
            if (l.removed || l.capture !== phaseCapture) continue;
            if (l.once) this.#remove(event.type, l);
            eventState.setPassive(event, l.passive);
            invoke(l.callback, this, event);
            eventState.setPassive(event, false);
            if (eventState.stoppedImmediately(event)) break;
          }
          if (eventState.stoppedImmediately(event)) break;
        }
      }
    } finally {
      notCanceled = eventState.end(event);
    }
    return notCanceled;
  }
}
idlClass(EventTarget, "EventTarget");

// A listener that throws doesn't stop the dispatch; the error is reported.
function invoke(callback, target, event) {
  try {
    if (typeof callback === "function") {
      callback.call(target, event);
    } else {
      const handle = callback.handleEvent;
      if (typeof handle !== "function") throw new TypeError("the listener has no handleEvent method");
      handle.call(callback, event);
    }
  } catch (e) {
    console.error("Uncaught error in event listener:", e instanceof Error && e.stack ? `${e}\n${e.stack}` : e);
  }
}

defineGlobal("Event", Event);
defineGlobal("CustomEvent", CustomEvent);
defineGlobal("EventTarget", EventTarget);

export { CustomEvent, Event, EventTarget };
