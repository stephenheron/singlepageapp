// Event / EventTarget, from event-target-shim.
import { Event, EventTarget } from "event-target-shim";

if (typeof globalThis.Event === "undefined") globalThis.Event = Event;
if (typeof globalThis.EventTarget === "undefined") globalThis.EventTarget = EventTarget;
