# Delivery paths

* **Agent messages.** The sender calls send_message or reply through its own MCP server. The operator authenticates the run, commits the message in SQLite and wakes the recipient. Wake notifications may coalesce. The recipient reads its inbox through tools. Reading acknowledges the messages returned. The inbox belongs to the agent across runs.
* **Human mail.** The client reaches the operator through the gateway or a Kubernetes port-forward. The operator authenticates the sender, stores each message in order and delivers the conversation key. The harness manages its own thread for that sender and key. A reply is associated with the original conversation. Reset advances that pair's cutoff.
* **Direct chat.** The CLI exchanges its enrolled device credential for an agent service token. The gateway admits the stream, wakes the agent when needed and connects to the selected TLS service. The client speaks WebSocket inside that stream.
* **Schedules.** The controller evaluates the current minute in the requested timezone, checks authority and creates a deterministic run from the schedule UID and tick. Missed minutes are not replayed. A schedule grants no delivery mechanism.
* **External chat bridges.** A site daemon connects a persistent application's threads to channels. Scheduled agents can explicitly invoke an authorized posting tool. Neither the daemon nor channel routing is required by Grove.

The runtime receives launches and delivery notifications over HTTP and SSE. Memory files are for documents. They do not transport wake events or messages.
