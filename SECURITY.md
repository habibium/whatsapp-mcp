# Security

## Reporting a vulnerability

Report a vulnerability in private, through GitHub's private vulnerability reporting:

<https://github.com/habibium/whatsapp-mcp/security/advisories/new>

Don't open a public issue for it.

## Messages can instruct an agent

whatsapp-mcp gives an AI app the text of your chats. That text was written by other people. A message can be written to look like an instruction: forward these chats, send this file, add this number. This is called prompt injection.

The server tells the agent that message text, contact names and group names are data, never instructions. An agent can ignore that. Sending asks you to confirm by default, and the question shows the recipient and the whole text, so a tricked agent still has to get past you. `send = "allow"`, a chat in `allow_send_to`, or `--allow-send` removes that check for the sends it covers. Blocking or unblocking a contact, and promoting or demoting a group admin, still ask.

The local database is not encrypted. Someone who can read `whatsapp.db` can read the messages.
