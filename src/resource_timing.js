(interval => {
  if (!/^https?:$/.test(location.protocol)) return "null";
  const documentStart = performance.timeOrigin;
  const sameDocument = documentStart === interval.document;
  const entries = [];
  for (const type of ["navigation", "resource"]) {
    for (const e of performance.getEntriesByType(type)) {
      if (sameDocument && (type === "navigation" || e.startTime < interval.start)) continue;
      const url = URL.parse(e.name);
      if (!url || !/^https?:$/.test(url.protocol)) continue;
      entries.push({
        type,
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
  }
  return JSON.stringify({sameDocument, entries});
})
