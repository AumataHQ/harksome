"""One endpoint for the watcher and the Codex subprocess it launches."""
import os
import re


def endpoint():
    host = os.environ.get("COMET_HOST")
    if host is not None:
        if not re.fullmatch(r"[A-Za-z0-9.-]+", host) or "." not in host:
            raise ValueError("COMET_HOST must be a bare HTTPS hostname")
        return f"https://{host}/mcp"
    port = int(os.environ.get("COMET_PORT", "4317"))
    if not 1 <= port <= 65535:
        raise ValueError("Invalid COMET_PORT")
    return f"http://127.0.0.1:{port}/mcp"


if __name__ == "__main__":
    print(endpoint())
