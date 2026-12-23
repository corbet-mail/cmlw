// mail-names: a front for nested mail client names, a Cloudflare Worker.
//
// The free Cloudflare edge certificate covers a zone and one label below it only, so a two-label name cannot terminate TLS
// in front of a tunnel. A Workers custom domain gets its own free certificate. This Worker holds the nested name and forwards
// the request to the single-label name whose tunnel rule reaches the app (env.ORIGINS, a JSON map host => origin host).
//   * The app sees the origin host in `Host` and the name the user typed in `X-Forwarded-Host` (Bulwark's same-origin check
//     reads X-Forwarded-Host first).
//   * A redirect that names the origin host is rewritten to the name the user typed; cookies carry no Domain attribute, so
//     they stay on the typed name (a sign-in is per name).
//   * Bodies and WebSocket/EventSource streams pass through unchanged; nothing is cached or logged here.
export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    const origins = JSON.parse(env.ORIGINS);
    const origin = origins[url.hostname];
    if (!origin) return new Response("unknown host", { status: 421 });

    const target = new URL(request.url);
    target.hostname = origin;
    const headers = new Headers(request.headers);
    headers.set("X-Forwarded-Host", url.hostname);
    const upstream = await fetch(new Request(target, { method: request.method, headers, body: request.body, redirect: "manual" }));

    const location = upstream.headers.get("Location");
    if (!location) return upstream;
    const out = new Response(upstream.body, upstream);
    try {
      const loc = new URL(location, target);
      if (loc.hostname === origin) {
        loc.hostname = url.hostname;
        out.headers.set("Location", loc.toString());
      }
    } catch (_) {
      // a Location that is no URL stays as the app wrote it
    }
    return out;
  },
};
