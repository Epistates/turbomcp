// A TypeScript SDK (v2) MCP server whose tools use the server-to-client
// paths, on Streamable HTTP: `confirm` elicits (an inline request on the
// 2025 era, `input_required` on 2026-07-28), `count` reports progress, and
// `wait` runs until the client cancels it, which `was_cancelled` reports.
// The 2025 era is served with sessions, since a server can only send a
// request to a client it has a session with; the 2026-07-28 era is
// `createMcpHandler`'s. Listens on an ephemeral port and prints
// `READY <port>` once serving.
import { createServer } from 'node:http';
import {
    acceptedContent,
    createMcpHandler,
    fromJsonSchema,
    inputRequired,
    isLegacyRequest,
    McpServer,
    WebStandardStreamableHTTPServerTransport,
} from '@modelcontextprotocol/server';
import { toNodeHandler } from '@modelcontextprotocol/node';

const cancelled = new Set();
const confirmSchema = {
    type: 'object',
    properties: { ok: { type: 'boolean' } },
    required: ['ok'],
};
const object = (properties) =>
    fromJsonSchema({ type: 'object', properties, required: Object.keys(properties) });
const text = (t) => ({ content: [{ type: 'text', text: t }] });
const progress = (ctx, progress, total) =>
    ctx.mcpReq.notify({
        method: 'notifications/progress',
        params: { progressToken: ctx.mcpReq._meta?.progressToken, progress, total },
    });

const factory = () => {
    const server = new McpServer({ name: 'ts-flows', version: '1.0.0' });
    server.registerTool(
        'confirm',
        { description: 'Ask the user to confirm', inputSchema: object({ what: { type: 'string' } }) },
        async ({ what }, ctx) => {
            const message = `Confirm ${what}?`;
            let answer;
            if (ctx.mcpReq.envelope) {
                answer = acceptedContent(ctx.mcpReq.inputResponses, 'confirm');
                if (!answer) {
                    return inputRequired({
                        inputRequests: {
                            confirm: inputRequired.elicit({ message, requestedSchema: confirmSchema }),
                        },
                    });
                }
            } else {
                const result = await ctx.mcpReq.elicitInput({ message, requestedSchema: confirmSchema });
                answer = result.action === 'accept' ? result.content : undefined;
            }
            return text(answer?.ok === true ? `confirmed ${what}` : `declined ${what}`);
        },
    );
    server.registerTool(
        'count',
        { description: 'Count, reporting progress', inputSchema: object({ to: { type: 'integer' } }) },
        async ({ to }, ctx) => {
            for (let i = 1; i <= to; i++) await progress(ctx, i, to);
            return text(`counted to ${to}`);
        },
    );
    server.registerTool(
        'wait',
        { description: 'Wait until cancelled', inputSchema: object({ id: { type: 'string' } }) },
        async ({ id }, ctx) => {
            await progress(ctx, 1);
            await new Promise((resolve) => {
                const done = () => {
                    cancelled.add(id);
                    resolve();
                };
                if (ctx.mcpReq.signal.aborted) done();
                else ctx.mcpReq.signal.addEventListener('abort', done, { once: true });
            });
            return text('cancelled');
        },
    );
    server.registerTool(
        'was_cancelled',
        { description: 'Whether `wait` saw its cancellation', inputSchema: object({ id: { type: 'string' } }) },
        async ({ id }) => text(String(cancelled.has(id))),
    );
    return server;
};

// 2025 era: one transport and server per session.
const sessions = new Map();
const legacy = async (request) => {
    const id = request.headers.get('mcp-session-id');
    let transport = id ? sessions.get(id) : undefined;
    if (!transport) {
        if (id) return new Response('Session not found', { status: 404 });
        transport = new WebStandardStreamableHTTPServerTransport({
            sessionIdGenerator: () => crypto.randomUUID(),
            onsessioninitialized: (sid) => void sessions.set(sid, transport),
            onsessionclosed: (sid) => void sessions.delete(sid),
        });
        await factory().connect(transport);
    }
    return transport.handleRequest(request);
};
const modern = createMcpHandler(factory, { legacy: 'reject' });

const node = toNodeHandler({
    fetch: async (request, options) =>
        (await isLegacyRequest(request)) ? legacy(request) : modern.fetch(request, options),
});
const http = createServer((req, res) => void node(req, res));
http.listen(0, '127.0.0.1', () => {
    console.log(`READY ${http.address().port}`);
});
