import assert from "node:assert/strict";
import { on, once } from "node:events";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { stripTypeScriptTypes } from "node:module";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";
import test from "node:test";

const sources = [
	"extensions/pi-atm/extensions/pi-atm.ts",
	"crates/atm/assets/pi-atm/extensions/pi-atm.ts",
];
const model = { id: "probe", provider: "synthetic", contextWindow: 8192 };
const maxFrameBytes = 1_048_576; // atmd's inclusive input-line limit, including newline.
// Synthetic: stands in for pi-ai's `isContextOverflow`, which only a pi process has. It gives the verdict pi
// 1.5.2 gave for every captured reply (`piOverflow` in the overflow fixture, checked below).
const isContextOverflow = (reply) => /prompt is too long/i.test(reply?.errorMessage ?? "");
const piAi = `data:text/javascript,${encodeURIComponent(`export const isContextOverflow = ${isContextOverflow};`)}`;

// Each copy runs twice: on a pi that has the overflow test, and on one whose pi-ai cannot be imported.
for (const [source, hasOverflowTest] of sources.flatMap((source) => [[source, true], [source, false]])) {
	test(`${source}${hasOverflowTest ? "" : ", pi without an overflow test"}`, { timeout: 30_000 }, async (t) => {
		const dir = await mkdtemp(join(tmpdir(), "atm-pi-"));
		const server = createServer();
		const sockets = new Set();
		const frames = on(server, "frame", { signal: t.signal });
		const previousEnv = process.env;
		let teardown;
		process.env = { ...previousEnv, ATM_SOCKET: join(dir, "atm.sock"), ATM_DEBUG: "0", TMUX_PANE: "%42" };
		t.after(async () => {
			await teardown?.();
			process.env = previousEnv;
			await frames.return();
			for (const socket of sockets) socket.destroy();
			if (server.listening) await new Promise((resolve) => server.close(resolve));
			await rm(dir, { recursive: true, force: true });
		});
		server.on("connection", (socket) => {
			sockets.add(socket);
			socket.on("close", () => sockets.delete(socket));
			socket.on("error", (error) => server.emit("error", error));
			createInterface({ input: socket }).on("line", (line) => {
				try {
					server.emit("frame", { frame: JSON.parse(line), bytes: Buffer.byteLength(line) + 1 });
				} catch (error) {
					server.emit("error", error);
				}
			});
		});
		server.listen(process.env.ATM_SOCKET);
		await once(server, "listening");

		// Strip the real extension, not a copied projection helper. A unique URL
		// gives source and install mirror their own module-scoped connection.
		const stripped = stripTypeScriptTypes(await readFile(new URL(`../${source}`, import.meta.url), "utf8"));
		// The extension's pi-ai import: the stand-in, or left to fail as on a pi that does not offer it.
		const code = hasOverflowTest ? stripped.replace('"@mariozechner/pi-ai"', JSON.stringify(piAi)) : stripped;
		assert.notEqual(hasOverflowTest, code === stripped, "the extension no longer imports pi-ai under this name");
		const { default: install } = await import(`data:text/javascript;base64,${Buffer.from(`${code}\n// ${source} ${hasOverflowTest}`).toString("base64")}`);
		const handlers = new Map();
		// pi awaits the extension; the handlers are there before the first await either way.
		let thinking;
		const loading = install({ on: (name, handler) => handlers.set(name, handler), getThinkingLevel: () => thinking });
		assert.ok(handlers.has("agent_settled"), "handlers must not wait for pi-ai");
		await loading;
		const ctx = {
			model: { ...model, headers: { "X-Probe": "must-not-be-forwarded" } },
			sessionManager: {
				getSessionId: () => "frame-session",
				getEntries: () => [
					{ type: "message", message: { role: "assistant", usage: { input: 10, output: 20, cacheRead: 30, cacheWrite: 40, cost: { total: 0.25 } } } },
					{ type: "message", message: { role: "assistant", usage: { input: 4, output: 3, cacheRead: 2, cacheWrite: 1, cost: { total: 0.5 } } } },
				],
			},
			getContextUsage: () => ({ tokens: 4567 }),
		};
		teardown = () => handlers.get("session_shutdown")({}, ctx);
		async function emit(name, payload, context = ctx) {
			await handlers.get(name)(payload, context);
			for (;;) {
				const { value, done } = await frames.next();
				assert.equal(done, false, "forwarder ended before the event frame");
				const [{ frame, bytes }] = value;
				if (frame.type === "pi_event") {
					assert.deepEqual(frame.protocol_version, { major: 1, minor: 0 });
					assert.equal(frame.data.event, name);
					assert.equal(frame.data.session_id, "frame-session");
					assert.equal(frame.data.pid, process.pid);
					assert.equal(frame.data.tmux_pane, "%42");
					assert.deepEqual(frame.data.model, thinking === undefined ? model : { ...model, thinkingLevel: thinking });
					return { data: frame.data, bytes };
				}
			}
		}

		await t.test("startup and changes report the live thinking level", async () => {
			thinking = "medium";
			try {
				await emit("session_start", { type: "session_start", reason: "startup" });
				thinking = "high";
				const payload = { type: "thinking_level_select", level: "high", previousLevel: "medium" };
				assert.equal(typeof handlers.get(payload.type), "function", "thinking changes must be forwarded when idle");
				assert.deepEqual((await emit(payload.type, payload)).data.payload, payload);
			} finally {
				thinking = undefined;
			}
		});

		// Synthetic: conversation bodies larger than the daemon limit. These
		// must never displace the usage snapshot or prevent the terminal frame.
		const message = Object.freeze({ role: "assistant", content: Object.freeze([{ type: "text", text: "x".repeat(1_100_000) }]) });
		for (const name of ["context", "turn_end", "agent_settled"]) {
			await t.test(`${name} omits its conversation body`, async () => {
				const payload = Object.freeze(name === "turn_end"
					? { type: name, turnIndex: 0, message, toolResults: [] }
					: { type: name, messages: [message] });
				const { data, bytes } = await emit(name, payload);
				assert.ok(bytes <= maxFrameBytes, `${name} frame exceeds atmd's line limit`);
				assert.equal(Object.getPrototypeOf(data.payload), Object.prototype);
				assert.deepEqual(Object.keys(data.payload), [], `${name} must not forward conversation content`);
				assert.deepEqual(data.usage, name === "agent_settled" ? undefined : { cost: 0.75, tokens: 110, contextTokens: 4567 });
				assert.equal(message.content[0].text.length, 1_100_000, "pi's message was mutated");
			});
		}
		await t.test("missing usage never falls back to the context body", async () => {
			const { data } = await emit("context", { messages: [{ role: "assistant", content: [{ type: "text", text: "not a usage snapshot" }] }] }, {
				...ctx,
				sessionManager: { ...ctx.sessionManager, getEntries() { throw new Error("session unavailable"); } },
			});
			assert.deepEqual(data.payload, {});
			assert.deepEqual(data.usage, {});
		});
		await t.test("other event payloads remain intact", async () => {
			const payload = { type: "tool_call", toolName: "read", toolCallId: "call-probe", input: { path: "note.txt" } };
			const { data } = await emit("tool_call", payload);
			assert.deepEqual(data.payload, payload);
			assert.equal(data.usage, undefined);
		});

		// Captured: pi 1.5.2, 2026-11-25, sealed private-tmux TUI against a
		// loopback fake provider, trace extension. Each row is what pi handed
		// an extension, reduced to the fields pi-atm reads.
		const runs = new Map();
		for (const line of (await readFile(new URL("../crates/atm-pi-adapter/tests/fixtures/pi_turn_stop_events_1.5.2.jsonl", import.meta.url), "utf8")).trim().split("\n")) {
			const row = JSON.parse(line);
			const key = `${row.api}/${row.scenario}`;
			runs.set(key, [...(runs.get(key) ?? []), row]);
		}
		/** Replays one captured run and returns its `agent_settled` frame. */
		async function settle(key) {
			let settled;
			for (const row of runs.get(key)) settled = await emit(row.event, Object.freeze(row.payload));
			return settled.data;
		}
		const errorStops = {
			"completions/t500all": "transient",
			"completions/flag": "content_flag",
			"completions/cfilter": "content_flag",
			"completions/quota": "limit",
			"completions/limit": "limit",
			"responses/flagstream": "content_flag",
			"responses/failedstream": "content_flag",
		};
		for (const [key, errorClass] of Object.entries(errorStops)) {
			await t.test(`${key}: a turn that died on a provider error settles as error/${errorClass}, without its text`, async () => {
				const data = await settle(key);
				assert.deepEqual(data.payload, { stopReason: "error", errorClass });
				const sent = JSON.stringify(data);
				for (const row of runs.get(key)) {
					const text = row.payload.message?.errorMessage;
					if (text) assert.ok(!sent.includes(text.slice(0, 24)), "the provider's error text left pi");
				}
			});
		}
		for (const key of ["completions/ok", "completions/t500x1", "completions/reset1", "responses/ok"]) {
			await t.test(`${key}: a normal or recovered run settles as stop, with no error class`, async () => {
				assert.deepEqual((await settle(key)).payload, { stopReason: "stop" });
			});
		}
		await t.test("an aborted run settles as aborted, with no error class", async () => {
			assert.deepEqual((await settle("completions/hold")).payload, { stopReason: "aborted" });
		});
		await t.test("a settle with no reply in its run carries no earlier run's stop reason", async () => {
			await settle("completions/flag");
			assert.deepEqual((await emit("agent_settled", { type: "agent_settled", aborted: false })).data.payload, {});
		});
		await t.test("an error no rule knows is class other", async () => {
			// Synthetic: no capture has an error outside the three named classes.
			await emit("turn_end", { type: "turn_end", message: { role: "assistant", stopReason: "error", errorMessage: "401: no such key" } });
			assert.deepEqual((await emit("agent_settled", { type: "agent_settled", aborted: false })).data.payload, { stopReason: "error", errorClass: "other" });
		});

		// Captured: pi 1.5.2, 2026-11-26, sealed private-tmux TUI against a
		// loopback fake provider, trace extension: Escape pressed during pi's
		// retry backoff (t500esc), and retries left to run out (t500all). Each
		// settle row carries the session's context_edit entries at that moment.
		const retryRuns = new Map();
		for (const line of (await readFile(new URL("../crates/atm-pi-adapter/tests/fixtures/pi_retry_cancel_events_1.5.2.jsonl", import.meta.url), "utf8")).trim().split("\n")) {
			const row = JSON.parse(line);
			retryRuns.set(row.scenario, [...(retryRuns.get(row.scenario) ?? []), row]);
		}
		/** Replays a run; its settle sees the captured context edits, or `entries` when given. */
		async function settleRetryRun(rows, { settle = {}, entries } = {}) {
			let settled;
			for (const row of rows) {
				const read = entries ?? (() => (row.contextEdits ?? []).map((edit) => ({ type: "context_edit", ...edit })));
				const context = row.event === "agent_settled" ? { ...ctx, sessionManager: { ...ctx.sessionManager, getEntries: read } } : ctx;
				settled = await emit(row.event, Object.freeze({ ...row.payload, ...(row.event === "agent_settled" ? settle : {}) }), context);
			}
			return settled.data.payload;
		}
		await t.test(hasOverflowTest
			? "a retry the operator cancelled with Escape settles as aborted, not as a provider error"
			: "without pi's overflow test an omitted reply is never taken for a cancelled retry", async () => {
			assert.deepEqual(await settleRetryRun(retryRuns.get("t500esc")), hasOverflowTest ? { stopReason: "aborted" } : { stopReason: "error", errorClass: "transient" });
		});
		// Captured: pi 1.5.2, 2026-11-26, sealed private-tmux TUI against a loopback fake provider, trace
		// extension. The provider's 400 text is synthetic ("prompt is too long (server error)": pi's overflow
		// test accepts it and ATM classes it transient). pi omitted the reply and settled with no retry: with
		// nothing to compact it sent no compaction event at all; with history to summarise, the summary
		// request failed too. `piOverflow` is what pi-ai's own isContextOverflow said in that pi process.
		const overflowRuns = new Map();
		for (const line of (await readFile(new URL("../crates/atm-pi-adapter/tests/fixtures/pi_overflow_recovery_events_1.5.2.jsonl", import.meta.url), "utf8")).trim().split("\n")) {
			const row = JSON.parse(line);
			overflowRuns.set(row.scenario, [...(overflowRuns.get(row.scenario) ?? []), row]);
		}
		assert.deepEqual([...overflowRuns.keys()], ["overflow_nothing_to_compact", "overflow_summary_failed"]);
		for (const [scenario, rows] of overflowRuns) {
			await t.test(`${scenario}: a failed overflow recovery is a provider error, never a cancelled retry`, async () => {
				for (const row of rows.filter((row) => "piOverflow" in row)) assert.equal(isContextOverflow(row.payload.message), row.piOverflow, "the stand-in disagrees with pi");
				assert.deepEqual(await settleRetryRun(rows), { stopReason: "error", errorClass: "transient" });
			});
		}
		await t.test("retries that ran out still settle as error/transient, whatever earlier tries pi omitted", async () => {
			assert.deepEqual(await settleRetryRun(retryRuns.get("t500all")), { stopReason: "error", errorClass: "transient" });
		});
		await t.test("pi's abort flag on the settle wins over the last reply's error", async () => {
			// Synthetic: the review's SDK abort() during backoff gave aborted:true and no later turn_end.
			assert.deepEqual(await settleRetryRun(retryRuns.get("t500all"), { settle: { aborted: true } }), { stopReason: "aborted" });
		});
		await t.test("an omitted reply that is not transient stays an error", async () => {
			// Synthetic: pi's overflow recovery omits the failed reply too; when its compaction fails the seat is stuck.
			const rows = [
				{ event: "turn_end", payload: { type: "turn_end", message: { role: "assistant", stopReason: "error", errorMessage: "400: context_length_exceeded" }, messageEntryId: "overflow-1" } },
				{ event: "agent_settled", payload: { type: "agent_settled", aborted: false }, contextEdits: [{ targetId: "overflow-1", replacement: null }] },
			];
			assert.deepEqual(await settleRetryRun(rows), { stopReason: "error", errorClass: "other" });
		});
		await t.test("a session that cannot be read never loses the settle or hides the error", async () => {
			const payload = await settleRetryRun(retryRuns.get("t500esc"), { entries() { throw new Error("session unavailable"); } });
			assert.deepEqual(payload, { stopReason: "error", errorClass: "transient" });
		});
	});
}
