(interval => {
  if (!/^https?:$/.test(location.protocol)) return "null";
  const documentStart = performance.timeOrigin;
  const sameDocument = documentStart === interval.document;
  // This world is private to the reader. Freeze the browser's list once so
  // in-flight loads and page-side buffer clears cannot shift later batches.
  const key = Symbol.for("kwin-mcp Resource Timing export");
  if (interval.cursor === 0) {
    globalThis[key] = performance.getEntriesByType("navigation")
      .concat(performance.getEntriesByType("resource"))
      .filter(e => (!sameDocument || (e.entryType !== "navigation" && e.startTime >= interval.start))
        && e.responseEnd > 0 && /^https?:/.test(e.name));
  }
  const timeline = globalThis[key];
  if (!timeline) return JSON.stringify({lost: true});
  const end = Math.min(interval.cursor + interval.batch, timeline.length);
  const entries = [];
  for (const e of timeline.slice(interval.cursor, end)) {
    const url = URL.parse(e.name);
    if (!url || !/^https?:$/.test(url.protocol)) continue;
    entries.push({
      type: e.entryType,
      origin: url.origin + "/",
      start: new Date(documentStart + e.startTime).toISOString(),
      duration: e.duration,
      wait: e.responseStart ? e.responseStart - e.startTime : e.duration,
      initiator: e.initiatorType,
      protocol: e.nextHopProtocol,
      status: e.responseStatus || 0,
      encoded: e.encodedBodySize,
      decoded: e.decodedBodySize,
      transfer: e.transferSize
    });
  }
  const done = end === timeline.length;
  if (done) delete globalThis[key];
  return JSON.stringify({sameDocument, entries, done, end});
})
