"""Check a TurboMCP demo process. Pass the server command after --."""
import argparse
import asyncio
import json
import time


async def check(server, seconds):
    async def send(method, params, ident=None):
        message = dict(jsonrpc="2.0", method=method, params=params)
        if ident is not None:
            message["id"] = ident
        server.stdin.write(json.dumps(message).encode() + b"\n")
        await server.stdin.drain()

    async def receive():
        line = await asyncio.wait_for(server.stdout.readline(), 15)
        reply = json.loads(line)
        if reply.get("jsonrpc") != "2.0" or ("result" in reply) == ("error" in reply):
            raise ValueError(reply)
        return reply

    async def request(method, params, ident):
        await send(method, params, ident)
        reply = await receive()
        if reply.get("id") != ident:
            raise ValueError(reply)
        return reply

    version = "2025-11-25"
    params = dict(protocolVersion=version, capabilities={},
                  clientInfo=dict(name="stdio-check", version="1"))
    init = (await request("initialize", params, 0))["result"]
    if init["protocolVersion"] != version or "tools" not in init["capabilities"]:
        raise ValueError(init)
    await send("notifications/initialized", {})
    tools = (await request("tools/list", {}, "list"))["result"]["tools"]
    if not any(t["name"] == "add" and t["inputSchema"]["type"] == "object" for t in tools):
        raise ValueError(tools)
    bad = await request("unknown/method", {}, "unknown")
    if bad["error"]["code"] != -32601:
        raise ValueError(bad)
    overflow = await request("tools/call", dict(name="add", arguments=dict(a=2**63-1, b=1)), "max")
    if not (overflow.get("result", {}).get("isError") or
            overflow.get("error", {}).get("code") == -32602):
        raise ValueError(overflow)

    start = time.monotonic()
    samples = []
    count = 0
    while not count or time.monotonic() - start < seconds:
        pending = {}
        for _ in range(16):
            count += 1
            pending[count] = time.monotonic()
            await send("tools/call", dict(name="add", arguments=dict(a=count, b=2)), count)
        while pending:
            reply = await receive()
            ident = reply["id"]
            samples.append(time.monotonic() - pending.pop(ident))
            result = reply["result"]
            if result.get("isError") or result["content"][0]["text"] != str(ident + 2):
                raise ValueError(reply)
    elapsed = time.monotonic() - start
    samples.sort()
    print(f"{count} calls in {elapsed:.2f}s, {count/elapsed:.0f} calls/s",
          *(f"p{p}={1000*samples[(count*p-1)//100]:.3f}ms" for p in (50, 95, 99)))
    server.stdin.close()
    if await asyncio.wait_for(server.stdout.read(1), 15) or await server.wait():
        raise RuntimeError("unexpected output or nonzero exit")


async def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--seconds", type=int, default=0)
    parser.add_argument("command", nargs="+")
    args = parser.parse_args()
    server = await asyncio.create_subprocess_exec(
        *args.command, stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE)
    try:
        await asyncio.wait_for(check(server, args.seconds), args.seconds + 60)
    finally:
        if server.returncode is None:
            server.kill()
            await server.wait()


if __name__ == "__main__":
    asyncio.run(main())
