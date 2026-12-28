// A stand-in for ComfyUI: the endpoints the job queue uses, with ComfyUI's own
// shapes (server.py and execution.py of the version on the development host).
//
//   node fake-comfy.mjs <port>
//
// A prompt says what it does: {"ms": 500, "mb": 200, "fail": true}. The memory it
// takes stays until POST /free, like the models ComfyUI keeps.

import http from "node:http";

const port = Number(process.argv[2]);
const running = [];
const pending = [];
const history = {};
let kept = [];
let number = 0;

const item = (p) => [p.number, p.id, p.prompt, { client_id: p.client, create_time: 0 }, []];
const end = (p, ok) => {
  clearTimeout(p.timer);
  running.splice(running.indexOf(p), 1);
  history[p.id] = { prompt: item(p), outputs: {}, status: { status_str: ok ? "success" : "error", completed: ok, messages: [] } };
  next();
};
const next = () => {
  if (running.length || !pending.length) return;
  const p = pending.shift();
  running.push(p);
  if (p.prompt.mb) kept.push(Buffer.alloc(p.prompt.mb << 20, 1));
  p.timer = setTimeout(() => end(p, !p.prompt.fail), p.prompt.ms ?? 100);
};

http
  .createServer((req, res) => {
    let body = "";
    req.on("data", (d) => (body += d));
    req.on("end", () => {
      const say = (v, status = 200) => {
        res.writeHead(status, { "content-type": "application/json" });
        res.end(JSON.stringify(v));
      };
      const json = body ? JSON.parse(body) : {};
      const path = `${req.method} ${req.url}`;
      if (path === "GET /queue") return say({ queue_running: running.map(item), queue_pending: pending.map(item) });
      if (path.startsWith("GET /history/")) {
        const id = req.url.slice("/history/".length);
        return say(history[id] ? { [id]: history[id] } : {});
      }
      if (path === "POST /history") {
        for (const id of json.delete ?? []) delete history[id];
        return say({});
      }
      if (path === "POST /prompt") {
        const p = { number: number++, id: json.prompt_id ?? crypto.randomUUID(), prompt: json.prompt, client: json.client_id };
        pending.push(p);
        next();
        return say({ prompt_id: p.id, number: p.number, node_errors: {} });
      }
      if (path === "POST /queue") {
        for (const id of json.delete ?? []) {
          const at = pending.findIndex((p) => p.id === id);
          if (at >= 0) pending.splice(at, 1);
        }
        return say({});
      }
      if (path === "POST /interrupt") {
        // With no id ComfyUI stops whatever runs. The queue must never do that.
        if (!json.prompt_id) process.exit(9);
        const p = running.find((x) => x.id === json.prompt_id);
        if (p) end(p, false);
        return say({});
      }
      if (path === "POST /free") {
        kept = [];
        global.gc?.();
        return say({});
      }
      say({}, 404);
    });
  })
  .listen(port, "127.0.0.1");
