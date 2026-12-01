"""The model that bench/agent_eval.py scores, over the chat completions
protocol with tool calls. It imports only the standard library.

agent_eval.py keeps the conversation as a list of messages:

- system and user: {"role", "text"}.
- assistant: {"role", "text", "calls"}, each call {"id", "name", "input"}.
- tool: {"role", "id", "text"}, the result of the call with that id.

`ChatModel` makes one request from them and the tool schemas, and reads
the reply into a `Reply`.
"""

import dataclasses
import json
import time
import urllib.error
import urllib.request
from collections.abc import Callable

# The protocol is the chat completions API of OpenAI. Other providers
# and local servers work if they speak this protocol.
PATH = "/chat/completions"
# A busy server gets these replies; they get a retry.
RETRY = {429, 500, 502, 503}
TRIES = 4
SECONDS = 600


class ModelError(Exception):
    """The model server gave no reply that the run can use."""


@dataclasses.dataclass(frozen=True)
class Call:
    id: str
    name: str
    input: dict


@dataclasses.dataclass(frozen=True)
class Reply:
    """The text of the model, its tool calls, and why it stopped early:
    None, or the finish reason of a cut or filtered reply."""

    text: str
    calls: list[Call]
    stopped: str | None = None


class ChatModel:
    """One model at a server. `send` posts a body to a URL with headers
    and gives the reply as JSON, so a test can give a fake."""

    def __init__(
        self,
        base_url: str,
        model: str,
        key: str | None = None,
        send: Callable[[str, dict, dict], dict] | None = None,
    ) -> None:
        self.url = base_url.rstrip("/") + PATH
        self.model = model
        self.headers = headers(key)
        self.send = send or post

    def __call__(self, messages: list[dict], tools: list[dict]) -> Reply:
        body = request_body(self.model, messages, tools)
        return read_reply(self.send(self.url, body, self.headers))


def headers(key: str | None) -> dict:
    """The headers of a request: with no key, no Authorization header,
    as a local server needs none."""
    sent = {"Content-Type": "application/json"}
    if key:
        sent["Authorization"] = f"Bearer {key}"
    return sent


def request_body(model: str, messages: list[dict], tools: list[dict]) -> dict:
    return {
        "model": model,
        "messages": [chat_message(message) for message in messages],
        "tools": [chat_tool(tool) for tool in tools],
    }


def chat_tool(tool: dict) -> dict:
    function = {"name": tool["name"], "description": tool["description"]}
    function["parameters"] = tool["input_schema"]
    return {"type": "function", "function": function}


def chat_message(message: dict) -> dict:
    role, text = message["role"], message["text"]
    if role == "tool":
        return {"role": role, "tool_call_id": message["id"], "content": text}
    if role == "assistant" and message["calls"]:
        calls = [function_call(call) for call in message["calls"]]
        return {"role": role, "content": text or None, "tool_calls": calls}
    return {"role": role, "content": text}


def function_call(call: dict) -> dict:
    function = {"name": call["name"], "arguments": json.dumps(call["input"])}
    return {"id": call["id"], "type": "function", "function": function}


def read_reply(reply: dict) -> Reply:
    """The first choice of a reply."""
    try:
        choice = reply["choices"][0]
        message = choice["message"]
        calls = [read_call(call) for call in message.get("tool_calls") or []]
    except (KeyError, IndexError, TypeError) as error:
        raise ModelError(f"the reply has no choice: {error!r}") from None
    finish = choice.get("finish_reason")
    stopped = finish if finish in ("length", "content_filter") else None
    return Reply(message.get("content") or "", calls, stopped)


def read_call(call: dict) -> Call:
    """A tool call. Arguments that are not a JSON object become an empty
    input, which the tool then refuses."""
    try:
        given = json.loads(call["function"]["arguments"] or "{}")
    except ValueError:
        given = {}
    name = call["function"]["name"]
    return Call(call["id"], name, given if isinstance(given, dict) else {})


def post(url: str, body: dict, sent_headers: dict) -> dict:
    """The JSON reply to one POST, with a retry while the server is busy."""
    data = json.dumps(body).encode()
    for attempt in range(1, TRIES + 1):
        try:
            sent = urllib.request.Request(url, data=data, headers=sent_headers)
            with urllib.request.urlopen(sent, timeout=SECONDS) as response:
                return json.load(response)
        except urllib.error.HTTPError as error:
            said = error.read().decode(errors="replace")
            if error.code not in RETRY or attempt == TRIES:
                raise ModelError(f"{url} answered {error.code}: {said}") from None
            time.sleep(float(error.headers.get("retry-after") or 10))
        except (urllib.error.URLError, TimeoutError, ValueError) as error:
            raise ModelError(f"{url}: {error}") from None
    raise ModelError(f"{url}: no reply")
