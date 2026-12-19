# Data Leviathan

KnownSphere answers community questions using a shared library of notes and files in the current Discord server. The existing MCP child handles search. BM25 keyword search works immediately. [PDF imports](#pdf-imports) run a local converter on demand. You can also [enable local embeddings](#optional-local-embeddings) for questions phrased differently from the documents.

## Community Q&A

**A message to pin in your help channel**

> Have a quick question? Try `Data Leviathan, how do I join?` or `find the event schedule in Data Leviathan`. No mention needed. The bot answers here and links to the source. Type `data-leviathan list` to see what’s available. If a detail is missing, try a different keyword, then ask the team.

**Add a recurring answer** as the server owner or an administrator. Send both lines in one message in server chat, a forum post or a comment.

```text
Add to Data Leviathan: Q: Where does the Lantern group meet?
A: We meet on Fridays in room 304.
```

**In Vietnamese**, attach a file such as `server_rule.md` to the same message as `Thêm cái này vào Data Leviathan cho tôi được không?`. For a typed entry, use `Thêm vào Data Leviathan: Buổi họp diễn ra lúc 19h thứ Sáu.` The bot checks your administrator permissions and confirms publication for the whole server. Check the result with `data-leviathan list`. If the file is on an earlier message, attach it again.

Plain text also works. For a more useful source list, start a note with a short `Q:` line. The bot displays up to 80 characters of that question beside the note name. Each note gets a name such as `qa-12345.md`, where the number is the Discord message ID. The confirmation includes the name. Reposting identical text returns the saved name. Use `!knowsphere rag remove qa-12345.md` with the actual name to retire an answer. Publish the updated answer in a new message.

**For many common questions**, attach a single `faq.md` or `faq.txt` to `Add this to Data Leviathan`. Replace these examples with your community's actual information.

```text
Q: How do I join the Lantern group?
A: Visit the welcome desk before your first meeting.

Q: Where does the Lantern group meet?
A: We meet on Fridays in room 304.

Q: Where can I park my bicycle?
A: Use the racks by the west entrance.
```

Keep each question on a separate line starting with `Q:` or `Question:` and put the answer below it. Short question lines stay with their answers during retrieval. Re-upload the exact filename to update all its answers together.

Members can ask `Data Leviathan, where can I park my bike?`, `find bicycle parking in Data Leviathan` or `data-leviathan find bicycle parking`. Direct requests work in server chat and eligible forum posts. A named search uses only the current question and server sources. It can try alternate keywords and read neighboring passages. The bot supplies line references and links to the Discord publication. For notes, line numbers start at the beginning of the saved text. If no answer has a valid passage citation, it says it couldn’t verify an answer. Chat history, personal memory and web tools stay out of these searches. Questions do not create library entries.

## Publish and verify a file

The server owner or a member with **Administrator** permission can publish directly in chat or a forum thread using the first two requests below. In a forum thread, the bot handles publication before choosing a chat model. Run the `!knowsphere rag` commands outside eligible forum threads. Replace `!knowsphere` with the configured prefix if needed.

| Command | What happens |
| --- | --- |
| `data-leviathan add <text>` | Publish the typed text as a shared Q&A note. |
| `Add this to Data Leviathan` | Publish one file attached to this message. |
| `!knowsphere rag add` | Attach one file to this message. Reusing the exact filename replaces the previous version. |
| `!knowsphere rag list` | Show the exact filenames, including capitalization. |
| `!knowsphere rag status` | Check file and passage counts and see whether embeddings are off, building, ready or temporarily unavailable. |
| `!knowsphere rag reindex` | Rebuild keyword indexes from the saved text and refresh any configured embeddings. |
| `!knowsphere rag remove guide.md` | Stop retrieving this file and discard its vector cache. |

**Every publication is server-wide.** There is no personal storage. Notes and files added in a private channel are searchable by the whole server. Use a channel everyone can read if everyone should be able to open the citation links. The skill accepts only the text supplied in the current request or one file on the same message. Ordinary messages, quoted text, forwarded messages and unrelated attachments are never ingested automatically. A retry or model change cannot publish data.

For a quick check, save the following text as `guide.md` and attach it to `Add this to Data Leviathan`.

```markdown
# Lantern club
We meet on Fridays in room 304.

The west entrance has bicycle parking.
```

1. Wait for the publication confirmation. Check for `guide.md` with `data-leviathan list`.
2. Ask “Data Leviathan, where does the Lantern club meet?” Look for room 304, a filename, a line reference and a link to the upload.
3. Ask “KnownSphere, what does this server's guide.md say about parking?” The model can read the surrounding text.
4. Ask “Data Leviathan, what is the club fee?” The bot should report that it cannot verify an answer.
5. Publish a revised copy to update it, or use `!knowsphere rag remove guide.md` to remove the example.

### PDF imports

Attach `paper.pdf` to `Add this to Data Leviathan` in chat or an eligible forum thread. The server owner or an administrator can also use `!knowsphere rag add` in regular chat. Once publication succeeds, ask `Data Leviathan, what does paper.pdf say about the sample size?` with a topic from your paper.

KnownSphere runs [Microsoft MarkItDown MCP](https://github.com/microsoft/markitdown/tree/main/packages/markitdown-mcp) locally over standard input and output. The bot passes the approved PDF bytes directly to the converter. Conversion needs no API key or listening port. The library saves the resulting Markdown under `paper.pdf`. It keeps `paper.md` as a separate document. Citations identify lines in the extracted Markdown and link to the Discord upload. Reindexing uses the saved text. To refresh the extraction, upload the same filename again. To remove it, use `!knowsphere rag remove paper.pdf`.

**Docker** includes the converter. Rebuild the image before trying the first PDF upload.

**Native installs** can install the pinned packages in a separate environment. Run these commands from the repository root with Python 3.11.

```bash
python3.11 -m venv "$HOME/.venvs/knowsphere-pdf"
"$HOME/.venvs/knowsphere-pdf/bin/python" -m pip install -r src/mcp/markitdown-requirements.txt
export RAG_MARKITDOWN_MCP="$HOME/.venvs/knowsphere-pdf/bin/markitdown-mcp"
```

Set `RAG_MARKITDOWN_MCP` in the bot's environment or `.env` to the absolute executable path without arguments. On Windows use the environment's `Scripts\markitdown-mcp.exe`. If unset, the bot looks for `markitdown-mcp` on PATH. Restart the bot after changing its environment. Other file types and existing searches work without the converter.

To verify a native install before connecting to Discord, export the path as above and run `cargo test --locked pdf_ingestion_with_markitdown_mcp -- --ignored`. The test generates a PDF and checks publication, search, replacement and removal in a temporary library.

Use an unlocked, text-based PDF. Run OCR on scans first. Check the extracted answers when a paper has complex tables or multiple columns. The bot converts one PDF at a time with a 30-second timeout. Empty, invalid, oversized or failed conversions leave any previous version in place.

### File limits

Use a PDF (`.pdf`) up to 8 MiB, or UTF-8 Markdown (`.md`, `.markdown`), plain text (`.txt`) or CSV (`.csv`). Each server can store 16 files. Each text file or converted PDF can contain up to 256 KiB of text and 1,024 passages. Split larger papers before uploading. Filenames can contain up to 80 letters, digits, spaces, dots, hyphens, underscores and parentheses. Each server can also store 64 typed notes of up to 4,096 characters and 32 passages each. Discord's message length limit still applies.

Use descriptive filenames and short headings. Separate topics with blank lines. In Markdown and text files, put each numbered rule on its own line. For example, `1: ...` and `2: ...` can have separate citations even without a blank line between them. Keep continuation lines with the rule they explain. The index splits long paragraphs and groups CSV lines into passages of up to 1,000 characters. Short Markdown headings or the first CSV line provide context. Include column names on the first line and keep each CSV record on one line for accurate references.

## How answers use the tools

KnownSphere searches when the latest typed question asks about this server, Data Leviathan or permission to post in a specific chat channel. In chat, use a normal way of addressing the bot, such as `KnownSphere, can I post invitations in #general?`. In an active forum thread, `Mình đăng ảnh lên kênh chat chung được không?` works on its own.

To ask for the source, reply to the bot with `Cite the server rule` or `Thử trích dẫn luật server xem nào`. KnownSphere searches current documents using your preceding question in that channel or thread. It can use a direct reply or your recent forum question even with memory off. Without a reply in ordinary chat it needs your saved conversation history. If the topic is missing, it asks for clarification. A follow-up that names a new topic starts a fresh search.

For posting questions, the bot uses only the shared library and requires a valid passage citation. Channel directions and access requirements can be relevant even when the documents say nothing about a specific kind of post. The bot is instructed to identify that gap and avoid guessing penalties. If it cannot verify a rule, it says so.

Earlier messages and attachment contents cannot enable a lookup. A general request such as `Retouch this photo` skips keyword search and query embeddings, and the model receives no document tools or new passages. A matching word in a published rule is insufficient. Quiz submissions also skip retrieval.

On eligible questions, the bot supplies up to three initial passages to the selected chat model. The model can use these read-only tools for more precise lookups.

| Tool | Model arguments | Result |
| --- | --- | --- |
| `data-leviathan` | `query`, optional exact `source` filename and `limit` from 1 to 5 | Ranked community Q&A notes and file passages |
| `rag_search` | `query`, optional exact `source` filename and `limit` from 1 to 5 | Ranked passages with source and line information |
| `rag_sources` | None | Filenames, Q&A titles, source IDs, links and passage counts |
| `rag_read` | `source_id`, `passage` starting at 1 and optional `count` from 1 to 3 | Consecutive passages from that version of the file |

The host supplies the server ID and rejects attempts to choose a different scope. A replacement gets a new upload ID. After a replacement, the model must use a current ID. Each model attempt can make up to four document calls and use up to twelve distinct passages. Repeated passages keep their citation IDs. The bot builds the citation links from Discord message metadata. A link under “Related server documents” is a suggested match when the model omitted a citation.

## Optional local embeddings

Use an embedding service you operate and trust. Set both variables in the bot environment and restart KnownSphere. Replace the example URL and model with your service's full embeddings endpoint and its model name.

```dotenv
RAG_EMBEDDING_URL=http://127.0.0.1:8080/v1/embeddings
RAG_EMBEDDING_MODEL=your-local-model
RAG_MIN_SIMILARITY=0.60
```

The URL accepts HTTP or HTTPS on `localhost`, a loopback address, a private IPv4 address or a unique-local IPv6 address. In Docker, loopback refers to the bot container. For a separate container or host, use a reachable private IP. The client disables proxies and redirects, rejects URL credentials, query strings and fragments, and sends no chat API key. Use HTTPS when crossing an untrusted network.

The endpoint receives a JSON POST with `model` and an `input` array containing up to 16 strings. During indexing each string contains a filename and passage. Searches send one string containing the query. A compatible response gives one vector per input, with zero-based indices. For one input a minimal example is

```json
{"data":[{"index":0,"embedding":[0.6,0.8]}]}
```

Use a consistent vector width from 1 to 4,096 and finite nonzero vectors. Responses are limited to 2 MiB. The bot normalizes vectors and combines cosine similarity and BM25 rankings using reciprocal rank fusion. The optional `RAG_MIN_SIMILARITY` sets the minimum cosine similarity, above 0 and at most 1. Raise it if unrelated passages appear. Lower it if known paraphrases are missed.

### Operations and recovery

- Files are searchable by keyword while two background workers build embeddings. Accessing a server after restart loads saved vectors or starts indexing missing ones. Use `rag status` to check progress.
- A query embedding has a two-second timeout. Document reads have a three-second budget including queue time. Endpoint outages trigger a 30-second pause before another attempt on access. Rejected inputs fall back to keyword search without pausing other servers.
- A new model name, URL, incompatible vector width or damaged cache triggers a rebuild. When replacing a model behind the same URL and name with another of the same width, run `rag reindex` in each affected server.
- Remove both embedding settings and restart to return to keyword-only search. Reindexing with embeddings disabled removes the saved vector caches for the current files.

## Data handling

Keep the working directory persistent and restrict access to it. Docker uses the existing `/data` volume. The child stores each server's source text and Discord message references in `.knownsphere_rag/<guild_id>.json`. The adjacent `*.vectors` files are rebuildable caches. Back up the JSON files and run one bot instance per storage directory.

Document search works independently of member memory. The configured chat provider receives retrieved passages and can request more through tools. Enabling embeddings also sends published passage text and search queries to the configured local endpoint. Treat both providers as part of your data boundary. When a document is removed, previous messages, chat history, backups and responses already in progress may still contain its information. Deleting the Discord upload alone leaves the stored copy available for retrieval.
