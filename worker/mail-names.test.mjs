import { test } from "node:test";
import assert from "node:assert/strict";
import worker from "./mail-names.mjs";

const env = { ORIGINS: JSON.stringify({ "web.mail.example.org": "mail.example.org" }) };

function upstream(t, response) {
  const real = globalThis.fetch;
  t.after(() => { globalThis.fetch = real; });
  const seen = [];
  globalThis.fetch = async (request) => { seen.push(request); return response; };
  return seen;
}

test("an unknown host is refused", async () => {
  const res = await worker.fetch(new Request("https://other.example.org/"), env);
  assert.equal(res.status, 421);
});

test("the request goes to the origin and names the typed host", async (t) => {
  const seen = upstream(t, new Response("ok"));
  await worker.fetch(new Request("https://web.mail.example.org/a?b=1"), env);
  assert.equal(seen[0].url, "https://mail.example.org/a?b=1");
  assert.equal(seen[0].headers.get("X-Forwarded-Host"), "web.mail.example.org");
});

test("a redirect to the origin is rewritten, one elsewhere is not", async (t) => {
  upstream(t, new Response(null, { status: 302, headers: { Location: "https://mail.example.org/in" } }));
  const res = await worker.fetch(new Request("https://web.mail.example.org/"), env);
  assert.equal(res.headers.get("Location"), "https://web.mail.example.org/in");
  upstream(t, new Response(null, { status: 302, headers: { Location: "https://id.example.net/login" } }));
  const other = await worker.fetch(new Request("https://web.mail.example.org/"), env);
  assert.equal(other.headers.get("Location"), "https://id.example.net/login");
});
