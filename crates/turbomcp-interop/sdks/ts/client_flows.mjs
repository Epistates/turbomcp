// A TypeScript SDK (v2) MCP client exercising the server-to-client paths
// against argv[2] in argv[3]'s era (`legacy` or `modern`): it answers an
// elicitation, collects a call's progress, and cancels a call the server is
// still running. Prints what it saw as one JSON line.
import { Client, StreamableHTTPClientTransport } from '@modelcontextprotocol/client';

const [url, era] = process.argv.slice(2);
const client = new Client(
    { name: 'ts-client', version: '1.0.0' },
    {
        capabilities: { elicitation: { form: {} } },
        versionNegotiation: { mode: era === 'modern' ? { pin: '2026-07-28' } : 'legacy' },
    },
);
const asked = [];
client.setRequestHandler('elicitation/create', async (request) => {
    asked.push(request.params.message);
    return { action: 'accept', content: { ok: true } };
});
await client.connect(new StreamableHTTPClientTransport(new URL(url)));

const text = (result) => result.content?.[0]?.text;

// Elicitation: the server asks mid-call, on either era's mechanism.
const confirmed = await client.callTool({ name: 'confirm', arguments: { what: 'the deploy' } });

// Progress: every report the server makes reaches the caller.
const progress = [];
const counted = await client.callTool(
    { name: 'count', arguments: { to: 3 } },
    { onprogress: (p) => progress.push([p.progress, p.total]) },
);

// Cancellation: the server reports once it is running, the client cancels on
// that report, and the server must see the cancellation.
const id = `ts-${era}`;
const controller = new AbortController();
let aborted = false;
try {
    await client.callTool(
        { name: 'wait', arguments: { id } },
        { signal: controller.signal, onprogress: () => controller.abort('the user cancelled') },
    );
} catch {
    aborted = true;
}
let cancelled = false;
for (let i = 0; i < 100 && !cancelled; i++) {
    cancelled = text(await client.callTool({ name: 'was_cancelled', arguments: { id } })) === 'true';
    if (!cancelled) await new Promise((r) => setTimeout(r, 50));
}

console.log(
    JSON.stringify({
        asked,
        confirmed: text(confirmed),
        progress,
        counted: text(counted),
        aborted,
        cancelled,
    }),
);
await client.close();
