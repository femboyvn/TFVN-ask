# KnownSphere

KnownSphere is a Discord bot for server chat. Members talk to it with a command, a mention, a reply, or a wake name. It answers through an OpenAI-compatible chat API, looks up weather, quotes, definitions, and encyclopedia summaries, and can remember a few preferences per member.

It also runs in one forum channel when you configure one. Each new post there is a chat thread, and the post's tags choose the model. See [Forum chat](docs/forum-chat.md).

The bot responds in guild channels. It ignores direct messages and messages from other bots.

## Discord app

Create an application and a bot in the Discord developer portal. Invite the bot to your server with the `bot` scope.

Enable the **Message Content** privileged intent. The process requests the `GUILDS`, `GUILD_MESSAGES`, `MESSAGE_CONTENT`, and `GUILD_MESSAGE_REACTIONS` gateway intents.

For ordinary channels, allow **View Channel**, **Send Messages**, **Read Message History**, and **Add Reactions**. Forum mode also needs **Send Messages in Threads**, **Manage Threads**, and **Manage Channels** on that forum. Details are in [docs/forum-chat.md](docs/forum-chat.md).

## Configure

Copy `.env.example` to `.env` in the working directory and replace the placeholder secrets, or export the variables below. The process loads `.env` when that file exists. `.env` and `endpoints.json` are gitignored.

`.env.example` sets `ENDPOINTS_CONFIG` to `endpoints.example.json`. That file lists two endpoints. Each one names an environment variable (`OPENAI_API_KEY`, `BACKUP_API_KEY`) instead of storing a key. `OPENAI_MODEL` must be one of the listed models and becomes the default.

| Variable | Required | Default | Purpose |
| --- | --- | --- | --- |
| `DISCORD_TOKEN` | yes | | Bot token |
| `ENDPOINTS_CONFIG` | no | `endpoints.json` if that file exists | Endpoint list. When unset and that file is absent, one endpoint is built from the `OPENAI_*` variables |
| `OPENAI_API_KEY` | yes, unless the endpoint file supplies keys | | Bearer token for the chat API. Also the key for the `openai` entry in `endpoints.example.json` |
| `BACKUP_API_KEY` | no | | Key for the `backup` entry in `endpoints.example.json` |
| `OPENAI_MODEL` | no | `gpt-4o-mini` | Default model. With an endpoint file, it must be listed there |
| `FALLBACK_MODEL` | no | the other configured models | `provider/model` tried after the requested model fails. It must be listed on that endpoint |
| `OPENAI_API_BASE_URL` | no | `https://api.openai.com/v1` | API origin for the single env endpoint. `OPENAI_BASE_URL` is used when this is unset |
| `COMMAND_PREFIX` | no | `!knowsphere` | Command prefix |
| `WAKE_NAMES` | no | `KnownSphere,TransGPT` | Up to 12 comma-separated names |
| `FORUM_TYPE_CHANNEL` | no | | Forum channel id. Omit to disable forum mode |
| `FORUM_MODELS` | no | | Extra forum model tags, comma-separated. See the forum guide |
| `CONVERSATION_STORE_PATH` | no | `.knownsphere_conversations.json` | Channel history file, read by the memory process |
| `MEMORY_STORE_PATH` | no | `.knownsphere_memories.json` | Preference file, read by the memory process |
| `RAG_MARKITDOWN_MCP` | no | `markitdown-mcp` on PATH | Local [PDF converter](docs/rag.md#pdf-imports) executable. Included in Docker. |

A base URL that already ends in `/chat/completions` is used unchanged. Any other base receives that suffix. Without an endpoint file, every model shares `OPENAI_API_BASE_URL` and `OPENAI_API_KEY`. With an endpoint file, each entry has its own base URL and key. Forum tag names are limited to 20 characters. A longer `provider/model` pair is shortened on the tag, and the reply still shows the full id.

Wake names are 2–32 characters: letters, numbers, spaces, hyphens, or underscores.

## Run

Install a stable Rust toolchain, then:

```bash
cargo run --locked --release
```

The bot logs in and prints `KnownSphere Bot is ready` on stderr. Stop it with Ctrl-C.

### Docker Compose

Put `.env` and `endpoints.json` beside `compose.yaml` on the Docker host. For a new installation, copy `endpoints.example.json` to `endpoints.json` and configure the providers and models. Keep keys in `.env` using `api_key_env`. The container runs as `knowsphere` (UID 10001) and needs read access to the file.

Compose mounts the file read-only at `/etc/knowsphere/endpoints.json` and sets `ENDPOINTS_CONFIG` to that path, overriding the value in `.env`. The `knowsphere-data` volume stays at `/data` for conversations, memories, forum state and other persistent data.

```bash
test -f ./endpoints.json && docker compose up -d --build knowsphere
```

If Docker reports **not a directory** for the old `/data/endpoints.json` mount, check `./endpoints.json` on the host. If it is a directory, move it aside and restore the real JSON file. If it is missing, restore it before starting Compose. Leave the existing data volume intact, including any old `/data/endpoints.json` directory. After updating `compose.yaml`, recreate the service with the same Compose project name to reuse the volume.

```bash
test -f ./endpoints.json && docker compose up -d --force-recreate knowsphere
docker compose ps knowsphere
```

### Standalone Docker

To use the same endpoint file without Compose, run the following from the directory containing `.env` and `endpoints.json`.

```bash
docker build -t knowsphere .
docker run --rm --env-file .env \
  --env ENDPOINTS_CONFIG=/etc/knowsphere/endpoints.json \
  --mount type=bind,source="$PWD/endpoints.json",target=/etc/knowsphere/endpoints.json,readonly \
  -v knowsphere-data:/data knowsphere
```

The image sets `CONVERSATION_STORE_PATH` and `MEMORY_STORE_PATH` under `/data`. Forum state is written in the working directory, which is `/data` in the image, so it stays on the volume too.

Pushes to `main` publish `ghcr.io/<repository>:main` and `ghcr.io/<repository>:sha-<commit>`.

## Chat

The default prefix is `!knowsphere`. Send it on its own to see help with examples for your server. You can put a space, tab or line break between the prefix and the command.

| Command | Action |
| --- | --- |
| `!knowsphere ask <message>` | Chat, including the reply chain |
| `!knowsphere <message>` | Same chat path |
| `!knowsphere new` | Send on its own to clear your chat history, quiz and model choice here. Saved preferences stay. |
| `!knowsphere summarize [1-100]` | Summarize recent user messages. Default 10 |
| `!knowsphere actions [1-100]` | List explicit action items. Default 30 |
| `!knowsphere decisions [1-100]` | List decisions and open questions. Default 30 |
| `!knowsphere rag add` | Admins can attach one file to publish it for the entire server. Reusing the exact filename replaces it. |
| `!knowsphere rag list` | List the server's published filenames (admins only) |
| `!knowsphere rag status` | Check document counts, search mode and embedding progress (admins only) |
| `!knowsphere rag reindex` | Rebuild search indexes from the saved files (admins only) |
| `!knowsphere rag remove <filename>` | Remove one document from future searches (admins only) |
| `!knowsphere help` | Show help in the channel |

You can also start a chat without the prefix.

- A mention of the bot.
- A reply to one of the bot's messages.
- A message that starts with a wake name, optionally after `hey`, `hi`, `hello`, `yo`, `ê`, `này`, or `alo`. Matching ignores case. `TransGPT, what should I wear?` works. `I called TransGPT yesterday` does not.
- A direct [Data Leviathan](#server-documents) request, such as `Data Leviathan, how do I join?`, works without a bot mention.

You can ask in another channel or forum thread while KnownSphere is still answering you. The 8-second cooldown applies separately to each member in each channel or thread. In a text channel, KnownSphere handles your requests in order while other members can chat at the same time. Everyone in a forum thread shares one conversation, so the bot answers comments in order.

Mention KnownSphere with `/plan learn Rust` to start a plan. Reply to each question or use its buttons. To revise the finished plan, reply to the message with the Markdown file.

Long answers arrive in messages of at most 1,900 characters. The bot replies without pinging you. The first message carries any files and the controls for the answer.

- **Retry** by adding 🔄 once per answer. If you hit the cooldown, wait for the time shown, then remove and re-add your reaction.
- **Change model** opens a menu only you can see. Selecting a model posts a new answer in the channel. On a quiz reply, the selection applies to the next turn.

`summarize`, `actions` and `decisions` use your requests to KnownSphere among the previous 100 messages in this channel. They cite Discord message links.

Outside forum threads, the first question uses `OPENAI_MODEL` by default. Later questions in that chat stay on the selected model. If your question starts with a command word, use `!knowsphere ask new ideas for dinner`. Extra words after `!knowsphere new` leave the chat intact.

## Server documents

**Data Leviathan** is the server's shared Q&A library. You can publish and look up recurring answers in chat, a forum post or a comment. Only the server owner and members with **Administrator** permission can publish, replace or remove entries. There are no personal libraries.

| Who | Example | Result |
| --- | --- | --- |
| Admin | `Add to Data Leviathan: The Lantern group meets on Fridays in room 304.` | Publishes a shared note |
| Admin | `Add this to Data Leviathan` with one supported file | Publishes the file or replaces the exact filename |
| Admin | `Thêm cái này vào Data Leviathan cho tôi được không?` with one supported file | Publishes the attachment from that message for the whole server |
| Member | `Data Leviathan, where does the Lantern group meet?` | Looks for a cited answer using this server's library only |
| Member | `Find the Lantern schedule in Data Leviathan` or `data-leviathan find Lantern schedule` | Runs the same search without a bot mention |
| Member | `data-leviathan list` | Lists the current sources and typed Q&A titles |

Local keyword search works without an extra service or key. For matches across different wording, an operator can [enable local embeddings](docs/rag.md#optional-local-embeddings). For a larger FAQ, [start with several Q&A pairs in one file](docs/rag.md#community-qa).

1. Choose a text-based PDF or a UTF-8 `.md`, `.markdown`, `.txt`, or `.csv` file. For example, put `The Lantern group meets on Fridays in room 304.` in `events.md`.
2. In chat or a forum thread, attach the file to **the same message** as `Add this to Data Leviathan`. Wait for the publication confirmation. Outside eligible forum threads, `!knowsphere rag add` also works.
3. Ask `Data Leviathan, where does the Lantern group meet?` in chat or an active forum post. The reply can cite `events.md` with a line number and a link to the upload message. Use specific words from the document for best results.
4. To update the information, publish the same filename again. To remove it, use `!knowsphere rag list` and `!knowsphere rag remove events.md` outside eligible forum threads. Match the exact filename and use your configured prefix.

**Publish only material everyone in the server may read.** Even a file added in a private channel can inform replies throughout the server. The link still requires access to the original message. Ordinary attachments and chat messages are never automatically added. Deleting the Discord upload does not delete the indexed copy. Removing a document leaves earlier replies and chat history in place.

**[PDF imports](docs/rag.md#pdf-imports)** use Microsoft MarkItDown MCP locally. Docker includes the converter. Native installations need the separate Python package for PDF uploads. Attach a text-based PDF up to 8 MiB. The bot indexes the Markdown under the original PDF filename, so use that name for updates and removal.

Each server can publish up to 16 files and 64 separate typed notes. Each text file or converted PDF can contain up to 256 KiB of text and 1,024 passages. Filenames can contain up to 80 letters, digits, spaces, dots, underscores, hyphens and parentheses. Use short headings, separate topics with blank lines, and include column names on the first line of a CSV.

**Ask about the server or a chat channel** to use the library during normal chat. Try `KnownSphere, what are this server's rules?` or `KnownSphere, mình đăng ảnh lên kênh chat chung được không?`. To ask for the source, reply to the bot with `Thử trích dẫn luật server xem nào`. To search just the library with a fresh question, use `Data Leviathan, where does the Lantern group meet?`.

KnownSphere checks the latest typed request in chat and forum threads. An ordinary question or photo retouch skips document search, even if a published file uses the same words. For a server question, the model can read up to three initial passages, search for more details and cite the original messages. These tools work with member memory turned off.

Files persist in `.knownsphere_rag/<guild_id>.json` under the working directory, on the existing `/data` volume in Docker. See the [RAG operator guide](docs/rag.md) for setup, troubleshooting and data handling.

## What it can look up

The chat model can call these tools. It is instructed to use them for live facts and to keep each source's wording and link.

| Ask for | Tool | Source |
| --- | --- | --- |
| Weather, clothes, travel, or an outdoor plan | `weather` | [Open-Meteo](https://open-meteo.com/) |
| A random quote or the quote of the day | `quote` | [Dumb APIs](https://dumbapis.com/) public-domain excerpts |
| The current time | `current_time` | The host clock, shown as UTC and as a Discord timestamp |
| Arithmetic | `calculate` | A local parser (`+`, `-`, `*`, `/`, parentheses, decimals, postfix `!`) |
| A chart of numbers or a formula | `plot` | A PNG chart (`line`, `bar`, or `scatter`) drawn by matplotlib in the Docker image |
| An Excel sheet, Markdown note, text, or code file | `export_file` | One Markdown attachment that bundles the requested parts |
| A dice roll | `roll_dice` | The host CSPRNG. Default is one six-sided die |
| An English definition | `define_word` | [Free Dictionary API](https://dictionaryapi.dev/) |
| Background facts | `search_encyclopedia` | [English Wikipedia](https://en.wikipedia.org/) |
| One current fact, such as a headline, release, or price | `web_search` | OpenAI web search on the chat endpoint answering that turn |
| A research question, a comparison, or more than one current fact | `research` | Two of those web searches on the same endpoint |
| A community FAQ answer | `data-leviathan` | This server's published notes and documents |
| Facts from this server's files | `rag_search` | Ranked passages, optionally filtered by exact filename |
| Available server documents | `rag_sources` | Filenames, Q&A titles, current source IDs and passage counts |
| The surrounding text in one file | `rag_read` | Up to three consecutive passages from a current upload |
| Which channel this is | `channel_context` | The Discord channel the bot is answering in |

A research question runs both searches together. The reply cites the links. An endpoint without web search says so instead of guessing. One reply uses either one `web_search` or one `research`.

Weather results are model forecasts, not official warnings. The quote API has no topic filter. Dictionary and Wikipedia results can be incomplete. Give a city for weather. The bot does not guess a member's location. A chart uses the numbers or formula in the request. The Docker image attaches it as a PNG. A host without Python 3 and matplotlib cannot draw one. An export request becomes one Markdown file attached to the reply. A sheet inside that file is a table plus a CSV block. The file is as long as the request, up to 8 MiB.

The bot reads the Discord age-restricted flag for the channel it is answering in. Threads, including forum posts, use the parent channel's flag. When that flag is on, adult topics are allowed. Sexual content about anyone under 18 stays refused, and a channel whose name says 18+ stays closed unless Discord marks it age-restricted. `channel_context` reports those same host facts.

The bot needs outbound HTTPS to Discord, your chat API, and the sources above.

## Memory

Memory is on until a member asks to turn it off. The bot saves a preference only when that member explicitly asks to remember, change, or remove it. Saying "I like crochet" does not store an interest.

To set a nickname, send `KnownSphere, call me Master` or `!knowsphere ask Gọi tôi là Master`. With memory enabled, the nickname follows you across channels in this server and survives restarts and `!knowsphere new`. You can check it with `KnownSphere, what do you remember about me?` Direct Data Leviathan questions use the shared library and skip personal memory.

Stored fields are a nickname, pronouns, up to 10 interests, and a reply style. Contact details, links, and sensitive topics are rejected. Members can ask what is saved, ask to forget it, or turn memory off and on.

History is the last 10 messages for that member in that channel, and only for non-forum chats. `!knowsphere new` clears that channel. Forgetting or turning memory off clears that member's history in the whole server and leaves everyone else untouched. Turning memory back on starts from an empty history.

Forum threads use the visible post as context. They do not write the conversation file. A fresh forum conversation is a new post.

Files, all gitignored:

| File | Contents |
| --- | --- |
| `.knownsphere_conversations.json` | Per-channel history |
| `.knownsphere_memories.json` | Preferences and the on/off flag |
| `.knownsphere_forum_state.json` | Forum activation time and renamed posts |
| `.knownsphere_model_locks.json` | Model kept for each guild chat and forum post |

Conversation history and memories live in a child process of the same binary (`knowsphere --memory-mcp`). Forum state and model locks are written in the working directory. Back up the files if you want to keep them across machines. A missing file starts empty.

## Forum channel

Set `FORUM_TYPE_CHANNEL` to a forum's numeric id. On startup the bot checks that the channel exists and is a forum, then adds one `provider/model` tag for each endpoint that lists a forum model. Members open a post, pick a model tag, and continue on that model until Change model. A post or reply can include text, images, and files. Posts created before the first successful start stay inactive. Changing the forum id starts a new activation time.

Prefix commands do not run inside an enrolled forum thread. Elsewhere, chat works as before.

Full behavior, tag order, and the permission list are in [docs/forum-chat.md](docs/forum-chat.md).

## Development

The crate is a single Rust binary, `knowsphere`, edition 2021. CI runs:

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

Tests do not call Discord or the chat API.

| Doc | Contents |
| --- | --- |
| [AGENTS.md](AGENTS.md) | Rules for changing the bot |
| [CODEBASE.md](CODEBASE.md) | Process layout, modules, and data formats |
| [CODING_CONVENTION.md](CODING_CONVENTION.md) | Rust style used in this repo |
| [docs/forum-chat.md](docs/forum-chat.md) | Forum setup for operators |
