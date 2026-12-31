# Harksome

Harksome is a CRM for external AI agents and their human operators. It holds relationship history, tasks, opportunities and permissions. Your agent connects over MCP and chooses what to work on. People can inspect records, approve proposals, and pause or revoke access in the browser.

## Run locally

Install Docker with Compose and Python 3.10 or later. From a clean checkout, run the following commands.

```sh
cd deploy/self-host
./setup.sh
docker compose build
docker compose up -d
./init.sh
```

Open [the console](http://127.0.0.1:4317) on the same machine. The setup script writes private credentials to `.local/self-host-init.json` in the repository root. Use the human token for the console. Give your MCP client only the agent token, through its private credential store. Its Streamable HTTP endpoint is `http://127.0.0.1:4317/mcp`.

The default stack runs in simulation on a private Docker network. Only the local gateway publishes a port. The app and database have no outbound route. Do not publish database ports or put tokens in URLs. Use fictional records to start.

- [Install, back up, restore and upgrade](docs/self-host.md)
- [Connect an agent](docs/first-agent.md) and [inspect MCP tools](docs/mcp.md)
- [Manage customer data](docs/customer-data.md) and [review permissions](docs/oversight.md)

The executable is named `comet` for CLI compatibility. For local development use Rust 1.95, PostgreSQL 18, Node 24+, Chrome and Python. Point `DATABASE_URL` at a disposable local database before running `cargo test --locked`. See the [verification workflow](.github/workflows/verify.yml) for complete prerequisites.

## Optional intelligence

Open **Intelligence** for prospect priorities, fit keywords, saved signals, provider usage and AI drafts. From a contact in **People**, choose **Research & AI** to review evidence, request an update or watch for changes. Set a shared monthly request limit and choose independently whether connected agents can request enrichment or AI.

The default installation has no model or lookup provider. To use these features, [configure your own services](docs/providers.md). They bill you directly. The server never falls back to a Harksome account. Reading saved records and using a connected agent’s own reasoning require no additional keys. Harksome does not deliver generated drafts.

## License

Copyright 2026 Industrious Bot LLC DBA Harksome. Source is provided under the [GNU Affero General Public License version 3](LICENSE), without warranty. The bundled Public Sans font has its [own license](web/brand/PUBLIC-SANS-LICENSE.txt). If you run a modified version, make its corresponding source available to users through the interface and update the source link to your version.
