# Application tools over HTTPS

Use an Application endpoint when tools must outlive a connected SDK process. Your service owns execution; Aex owns authorization, dispatch receipts and durable finish acknowledgements.

Declare the same JSON-schema tool descriptors on your backend and at session creation:

```js
import { Application, createApplicationHandler } from "@aexhq/sdk";
const descriptor = { name: "lookup", description: "Look up an item", input_schema: { type: "object", properties: { id: { type: "string" } }, required: ["id"] }, output_schema: { type: "string" } };
const handler = createApplicationHandler({
  credential: process.env.APPLICATION_TOKEN,
  tools: [{ ...descriptor, run: ({ id }) => `Item ${id}` }],
});
// Serve handler(request) from your web framework's HTTPS route.
const tools = [Application({
  endpoint: "https://your-service.example/tools",
  credential: process.env.APPLICATION_TOKEN,
  tools: [descriptor],
})];
```

Use a distinct random printable credential of at least 32 characters. Keep it on trusted backends. The endpoint must use HTTPS on port 443 without user information, query or fragment. Aex rejects private/reserved DNS destinations and redirects. Requests, responses, time and output are bounded.

A handler can return its result, report progress with `await context.progress(value)`, or call `await context.finish(value)` before its caller exits. A finish is acknowledged only after durable storage. The first committed result wins, including when callbacks and a returned result overlap. Repeating the same finish is safe; changing an acknowledged result fails. The SDK validates tool input and declared output schemas.

Request cancellation stops pending body reads and prevents tool dispatch when cancellation is observed before execution. Once a tool starts, it must cooperate with `context.signal`; cancellation cannot undo an external effect. Cancelled or failed handlers retain an explicit unknown outcome rather than replaying the invocation.

Completion URLs are scoped opaque capabilities for the configured gateway origin. Use `gatewayOrigin` explicitly for a self-hosted gateway. They do not carry an account key. Do not forward them to unrelated services.

Aex atomically claims each invocation before contacting your service. Overlapping requests for the same invocation cannot dispatch it again, and an uncertain call is never redispatched automatically. Inspect application state and committed history before deciding what to do. Session deletion invalidates completion authority and removes cached tool results after active work is cancelled. A failed cleanup stays pending without blocking independent grants or providers.

Ordinary `Tool({run})` callbacks return JSON directly and use their invocation signal and progress callback; durable `context.finish` belongs to Application handlers.
