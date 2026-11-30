# whatsapp-mcp

A single program that links your own WhatsApp as a device and serves it to AI apps over MCP, on your computer.

```
whatsapp-mcp login
```

Add the `whatsapp-mcp` binary to an AI app as a stdio MCP server. Two apps at once share one WhatsApp connection.

Data is stored in the platform data directory (`WHATSAPP_MCP_HOME` overrides it). It is not encrypted at rest.
