#!/usr/bin/env python3
"""Echo: a small example connector for atm.

It stands for one listed person. Whatever an agent sends that person, it sends
back to the agent as that person, with "echo: " in front. A real connector
would pass the text to another service here, and bring that service's replies
in the same way.

It uses only connector contract 1 (../README.md): `atm history` to read and
`atm send --as` to write. Set it up as a scoped channel, which atm then holds
to that one person:

    atm person add ada --reach helper

    [[channel]]
    name = "echo"
    command = "/usr/bin/python3"
    args = ["/path/to/echo.py", "ada", "/path/to/echo.cursor"]
    people = ["ada"]

Arguments: the person's name, a file to keep its place in, and optionally the
`atm` program to run (default: `atm` on the PATH).
"""

import json
import signal
import subprocess
import sys


def main():
    person = "@" + sys.argv[1]
    cursor = sys.argv[2]
    atm = sys.argv[3] if len(sys.argv) > 3 else "atm"
    # atmd stops a channel with TERM.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))

    # Pick up after the last message handled, or at the newest one on the first run.
    try:
        with open(cursor, encoding="utf-8") as saved:
            start = ["--after", saved.read().strip()]
    except FileNotFoundError:
        start = ["--last", "0"]
    history = subprocess.Popen(
        [atm, "history", "--follow", "--json", *start],
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, text=True,
    )
    for line in history.stdout:
        message = json.loads(line)
        if message["v"] != 1:
            sys.exit(f"echo: unknown history format {message['v']}")
        if wanted(message, person):
            reply(atm, person, message)
        with open(cursor, "w", encoding="utf-8") as saved:
            saved.write(message["id"])
    # atmd starts the channel again; `--after` then picks up where this left off. If atm refuses the saved
    # id because its state folder was replaced, delete the cursor file.
    sys.exit("echo: atm history ended")


def wanted(message, person):
    """A message an agent chose to send the person. Not the person's own messages on their way in, not a
    notice from atm, and not an agent's answer at the end of a turn: answering those would never end."""
    return (
        message["to"] == person
        and not message["from"].startswith("@")
        and not message["notice"]
        and not message["final_text"]
    )


def reply(atm, person, message):
    # The text goes in on standard input, so nothing in it is read as an option.
    sent = subprocess.run(
        [atm, "send", "--as", person, "--reply-to", message["id"]],
        input="echo: " + message["body"], capture_output=True, text=True,
    )
    if sent.returncode == 0:
        print(f"echoed {message['id']} as {sent.stdout.split()[0]}", flush=True)
    else:
        print(f"could not echo {message['id']}: {sent.stderr.strip()}", flush=True)


if __name__ == "__main__":
    main()
