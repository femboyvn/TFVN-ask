# Codebase

KnownSphere is a guild Discord companion. Members talk to it with a prefix, a mention, a reply, a wake name or a direct Data Leviathan request. It can also own one forum channel, where each new post is a chat thread bound to a model tag. Preferences and a short per-channel history are stored as JSON and reached through a local [MCP](https://modelcontextprotocol.io) stdio server.

The Cargo package is `knowsphere` (edition 2021). The crate is a binary only: `src/main.rs` declares every module. Repository: `https://github.com/kienfssc/TFVN-ask`.

## Processes

```
Discord gateway
      |
      v
knowsphere                 OpenAI-compatible POST /chat/completions
(serenity event loop) ---- web search and research
      |               ---- markitdown-mcp over stdio during PDF publication
      |
      | stdio JSON-RPC, child is `knowsphere --memory-mcp`
      v
MemoryServer  --->  conversations JSON + memories JSON
              --->  read-only tools (weather, quotes, dictionary, Wikipedia, charts)
              --->  guild documents and search indexes ---- optional local embeddings
```

`MemoryMcp::connect` in `src/mcp.rs` spawns `std::env::current_exe()` with `--memory-mcp`, performs `initialize`, sends `notifications/initialized`, and caches `tools/list`. Protocol version is `2025-11-25`. The child is killed when the parent drops it. The parent's `reqwest::Client` is for the chat API. The child builds its own client for skill tools.

After initialization the client writes requests and reads replies independently, matching them by JSON-RPC ID. The child runs up to four ordinary read-only tools and four document operations concurrently in separate pools. Additional calls wait in the parent. Memory and quiz operations run in request order in the child and stay available while the tools are busy.

If `FORUM_TYPE_CHANNEL` is set, startup resolves the channel, requires `ChannelType::Forum`, ensures model tags exist, and keeps a `ForumRuntime` on `State`. A bad forum id or a non-forum channel aborts the process.

## Modules

| File | Role |
| --- | --- |
| `src/main.rs` | Config, prompts, Discord handler, chat and report orchestration, message splitting |
| `src/turns.rs` | Conversation ordering, cooldowns and coordination of member-wide memory changes |
| `src/forum.rs` | Forum tags, eligibility, audience detection, shared thread context, titles and persistent pauses |
| `src/compaction.rs` | Bounded forum summaries, Discord history pagination and source verification |
| `src/mcp/summaries.rs` | Private summary cache, contributor checks and invalidation |
| `src/image_input.rs` | Image validation, OpenAI input limits, and local conversion of oversized attachments |
| `src/image_generation.rs` | Confirmation, photo analysis, image generation and editing |
| `src/retouch_zip.rs` | Original input audit, retouch previews and ZIP downloads |
| `src/mcp.rs` | MCP server and client, tool catalog, scope injection |
| `src/mcp/documents.rs` | Scoped document client and private management requests |
| `src/mcp/markitdown.rs` | On-demand Microsoft MarkItDown stdio client for PDF imports |
| `src/storage.rs` | Conversation and memory JSON stores, preference validation |
| `src/skills.rs` | Weather, quotes, clock, dice, charts, exports, plans, channel context, and dispatch into calculator, knowledge, plot, export, and plan |
| `src/calculator.rs` | Arithmetic parser used by the `calculate` and `plot` tools |
| `src/plot.rs` | Line, bar, and scatter sampling. `src/plot.py` draws the PNG with matplotlib |
| `src/formula.rs` | Numbered formula images in a reply. The caption under each formula is red. `src/formula.py` draws each PNG with matplotlib |
| `src/export.rs` | Markdown bundle for an Excel sheet, note, text, or source the member asked to download |
| `src/quiz.rs` | Quiz actions, intake and answer state, and grading |
| `src/quiz_ui.rs` | Private Discord quiz pages, answer menus, and forms |
| `src/schedule.rs` | Reminder and scheduled reply timing, storage, and tools available during delivery |
| `src/plan.rs` | Numbered choices for a `/plan` question, and the Markdown file: intention, focus, then steps |
| `src/knowledge.rs` | Free Dictionary API and English Wikipedia search |
| `src/data_leviathan.rs` | Community Q&A requests, source listing, restricted search guidance and tool selection |
| `src/rag.rs` | Admin-published guild files and notes, local passage ranking and Discord source citations |
| `src/rag/tools.rs` | Read-only document tool schemas, argument validation and bounded passage reads |
| `src/rag/embeddings.rs` | Local embedding client, vector cache, background indexing and hybrid ranking |
| `src/research.rs` | Parse and merge a two-query research request. The parent runs each query through `web_search`. |
| `src/tool_metrics.rs` | Track per-tool outcomes and elapsed time in the parent process |

## Message dispatch

`Handler::handle_message` drops messages with no `guild_id` and messages from bots. Gateway intents are `GUILDS`, `GUILD_MESSAGES`, `MESSAGE_CONTENT`, and `GUILD_MESSAGE_REACTIONS`.

1. When forum mode is on, take the lock `forum:{channel_id}`. In an eligible thread, `answer_forum_message` handles the message, including any pause or resume, and returns. Prefix commands do not run there.
2. A message equal to `COMMAND_PREFIX` shows help.
3. A message that starts with `COMMAND_PREFIX` followed by whitespace is a command. The same boundary applies in reports and reply history.
4. A direct `data-leviathan` request or a question such as “Find the schedule in Data Leviathan” enters the [community Q&A path](#server-documents) without a mention.
5. A model wake such as `Using demo model, explain lift` selects a model for the request.
6. A verified direct reply to the bot continues the exchange even when Discord includes the bot in the mentions. An empty reply becomes "Continue from the message I replied to." and skips the memory router.
7. A mention of the bot chats with mention markup removed. A mention with a leading `/plan` starts a new plan even in a reply.
8. A wake name at the start, optionally after hey/hi/hello/yo/ê/này/alo, chats. Matching is case-insensitive and requires a boundary.

A mention whose cleaned text starts with `/plan`, or a new forum topic whose opening message starts with `/plan`, starts a plan session. The first reply asks one question that follows from that message and does not attach a file. A later comment in that topic, a reply to the bot along that mention's reference chain, or a numbered choice continues the session. That turn asks one more question only when an important unknown is still unanswered and was not already asked. Otherwise it attaches the Markdown file. The bot counts questions from its Discord message controls. After three questions, it removes `plan_ask` and requests the plan file. The opening question calls `plan_ask`. The reply shows that question as `1: …`, `2: …`, and custom input last, with a button for each line. Custom opens a text box. A date, number, time, link, duration, short answer, or longer note keeps those choices and adds one button that opens a form. Several facts use one form with 1–5 labeled fields. A pick writes `Choice:` on the message, clears the answer buttons, keeps Change model, shows typing, and continues the session from that choice. An empty completion on that call is sent again on the same `provider/model`, up to three times. If it still fails, the error includes Try again, which repeats that choice. The `plan` skill attaches that file on the answer turn. If the model replies in prose, the same attempt asks once for the plan tool. A turn that attaches the file does not show choice buttons. To request changes, reply directly to the message with the finished plan. The bot reads that version and attaches a revised Markdown file. `/plan` is not a prefix command. Prefix commands, wake names, and other messages stay on the normal chat path.

The `/plan` question prompt adapts [Grill Me](.agents/skills/grilling/SKILL.md) and [Superpowers brainstorming](https://github.com/obra/superpowers/tree/main/skills/brainstorming). It asks the model to clarify the member's goal first, then ask about the most consequential unresolved decision whose prerequisites are settled. When the model can recommend a choice from the member's context, it puts that option first and explains why it fits.

Ordinary channels and threads outside the configured forum use `GuildChat::request` for dispatch and context selection. Other member conversation is ignored and never sent for AI classification.

Commands in `handle_command`:

| Command | Behavior |
| --- | --- |
| `help` | Show commands and examples using the configured prefix, wake names, default model and available features |
| `ask <text>` | Chat with the requester's verified reply context |
| `new` | A direct command with no arguments calls `conversation_reset` and clears the model choice for this guild, channel and member. Retries and extra text leave both intact. |
| `rag add` | Publish one attached server document or replace the exact filename |
| `rag list` | List this guild's published filenames |
| `rag status` | Check keyword and embedding index readiness |
| `rag reindex` | Rebuild the current server's indexes |
| `rag remove <filename>` | Remove the named server document |
| `summarize [1-100]` | Summarize the requester's messages to KnownSphere, default 10 |
| `actions [1-100]` | Find explicit action items in those messages, default 30 |
| `decisions [1-100]` | Find decisions and open questions in those messages, default 30 |
| anything else | Chat, same path as `ask` |

`!knowsphere` is the default prefix. Default wake names are `KnownSphere` and `TransGPT` (at most 12 names, each 2–32 letters, numbers, spaces, hyphens, or underscores).

Separate conversations run concurrently. Ordinary guild chat, reports, plans, quizzes and resets use the conversation key `{guild}:{channel}:{user}`. An eligible forum thread shares the key `forum:{thread}` across members. The bot holds that conversation's lock through delivery and any history write. The 8-second request cooldown uses the guild, channel and member in both cases. A request in a different channel or thread has its own cooldown.

Preferences and opt-out still apply across each member's channels in the guild. A batch containing `memory_forget`, `memory_off` or `memory_on` waits for active turns for that member in the guild to finish their writes. The turn then reloads quiz state and continues. This prevents an older reply from restoring erased history or saving a turn that ran while memory was off.

## Chat pipeline

`answer_prompt` builds a prompt from the member's text and up to 8 verified references, oldest first. `GuildChat::reference_context` follows direct replies in the same guild and channel. It keeps requests from this member addressed to KnownSphere and bot answers linked to those requests. A missing or mismatched link, a forward, another member or an unrelated message stops the chain. Replying to another member's bot answer still asks a new question. The other member's exchange and attachments stay out of the prompt.

History and reports share the live request parser. A bare `Using … model, …` directive counts as a past request only when it names a configured model and has a prompt. A current Change model selection cannot turn an unrelated sentence into a verified past request.

Plan continuations, earlier questions loaded by button ID, Markdown revisions and referenced retouch photos use the same ownership checks. A missing or unverified plan ancestor supplies no question text. The memory router receives only the latest typed request when `remember` is true. Then `generate_chat_response` builds the chat request.

`generate_chat_response`:

1. System prompt (`SYSTEM_PROMPT`) with a host channel note appended. `age_restricted` comes from the channel's Discord age-restricted flag. Threads, including forum posts, use the parent channel. A failed lookup stays closed. Explicit adult conversation is allowed only when that flag is true. Sexual content about minors stays forbidden in every channel. Channel name and topic are labels, not permission.
2. `memory_context` for this guild, user, and channel. When memory is on and no history override is passed, stored requester-only history is included (at most 10 messages).
3. Saved preferences as a user message labeled untrusted data, when memory is on and any field is set.
4. Memory-router notes, when present. The notes omit duplicate preference data so the chat model gets one current profile after all memory calls.
5. For an explicit server question, any [server document results](#server-documents) as untrusted data, then the unchanged member prompt.
6. Up to four model rounds with `chat_tools`. Each round may contain at most four tool calls. Tool errors are returned to the model as `{"error":...}`. When the model calls `channel_context`, the parent replaces the arguments with the facts resolved for this turn. A finished answer that used `weather` and omitted the word `open-meteo` gets an Open-Meteo line appended.
7. `retry_in_order` runs the attempts for this call. A chat answer passes one `provider/model` label, so `pinned_attempt` makes a single call. An empty completion is tried again on that same pair, up to three times. If a tool already attached choices, a chart, or a file, that result is sent without a caption. If the pair is still empty, the same model is tried on the next endpoint that lists it. A bare model name, used by the memory router and forum titles, still walks `EndpointSet::attempts`: the preferred model on each endpoint that lists it, then the other configured models, at most four attempts. `FALLBACK_MODEL`, set to `provider/model`, replaces that other-model walk with that one pair. Transport failures, HTTP errors, empty completions, and tool-loop failures try the next attempt when more than one was listed. Chat tools are read-only, so a failed attempt starts again from the original messages. If the stored label is no longer configured, the bot logs that and uses only the first default attempt.

The Discord reply ends with `provider/model` for the attempt that answered, for example `openai/gpt-4o-mini`. That label is not stored in conversation history. The first successful answer stores it in `.knownsphere_model_locks.json`. A guild chat uses `{guild}:{channel}:{user}`. A forum post uses `forum:{thread}`. Later messages in that chat reuse the pair. `new` clears the guild key. A failed model call does not write the file. The first Discord chunk replies to the member without pinging them and gets a 🔄 reaction and a Change model button. Later chunks are plain messages. A failed chat or report reply still includes Change model. Chunks are at most 1,900 Unicode characters. The splitter prefers line breaks outside code blocks, then breaks between lines or words. When a triple-backtick block spans messages, the splitter closes and reopens it, preserving short language tags and indentation. Scheduled messages include the member mention in the first chunk’s character budget. The first chunk also carries any chart images and export files. A rejected upload fails delivery so the caption alone cannot update history or the selected model. Export bytes are removed from the tool result before the model sees it, and conversation history stores the caption.

The member who sent the original message can add that 🔄 reaction once. The bot removes its reaction from that answer and posts a new one with its own 🔄. Another try uses the new answer's reaction. The bot's own reaction does not count, and the reaction only works on a message the bot itself marked. If the retry does not post a new answer, the same 🔄 is put back. A cooldown notice tells the member when to remove and re-add their own reaction. The cooldown and conversation lock still apply. In a forum thread the retry skips the one-answer guard and posts another reply. Help and cooldown replies do not get the reaction. A failed chat or report reply does, together with Change model. The bot needs the **Add Reactions** permission.

The same member can press Change model. The bot acknowledges the click privately before looking up the original request, then shows the menu only to that member. It also acknowledges a selection before loading Discord and quiz state. In a forum thread the menu lists that forum's model tags, showing the short tag and sending the full `provider/model`. Elsewhere it lists up to 25 configured `provider/model` pairs. Choosing one loads that member's message again. The HTTP message omits `guild_id`, so the interaction's server is used, and a message that names another server is refused. It then posts another answer with that pair, stores it as the chat's model, and clears the menu. The post's tags stay as they are. The cooldown and conversation lock still apply, and the same answer can be changed again after the new one is posted.

On success, and when the router did not set `skip_history`, the bot calls `conversation_append` with the full prompt and the full response. Forum answers do not append. They pass a `history_override` built from the thread, so the JSON conversation file is not the forum transcript. Forum turns still run the memory router, so an explicit preference request in a forum post can update memory. Visible thread text is still sent as context while memory is off, because that text is already in the channel.

Review requests can use `quiz_action` in addressed guild chat and eligible forum threads. The opening format question appears inside a Discord dropdown with choices for a quiz, a review sheet, or help with existing questions. A quiz keeps its own intake and submissions for one member in one channel. The quiz launcher opens a private Discord page with answer menus and forms. Quiz interactions save through the same journal as numbered replies.

For typed replies, the model checks the latest message and matching question prompts before the bot saves any numbered answers. Unrelated messages return to chat. Hint requests preserve earlier answers. The host sends the exact issued questions and private rubric to the grading model only when all answers are in or the learner requests a partial grade. It records a rendered quiz reply before sending it to Discord. The retry reaction replays that reply, and Change model applies to the next turn.

Reports do not use tools or memory. `GuildChat::report_input` selects up to the requested number of the member's own messages directed at KnownSphere from the 100 channel messages before the command. It verifies replies using Discord's embedded target or the same page of history. It strips mentions, clips each message to 600 characters and sends up to 16,000 characters of `{author, content, source_url}` JSON lines, oldest first. Only eligible messages count toward a length-limit notice. An empty selection skips the model. The report uses the chat's stored `provider/model`, or the Change model pick for that report, otherwise the default pair, as a single attempt. It does not write the lock file. The reply ends with `provider/model`.

## Server documents

[Operator guide](docs/rag.md). The MCP child owns one `rag::Store`. Explicit Data Leviathan additions in chat or forum threads reach the private `knowsphere/documents` method. Prefix commands such as `!knowsphere rag add` run only outside eligible forum threads. The handler verifies the channel and current Discord guild and member records for owner or Administrator permission before any management action. A failed lookup denies the command. Management is absent from both model catalogs.

For a [PDF upload](docs/rag.md#pdf-imports), the parent downloads up to 8 MiB from Discord. `DocumentClient::publish` checks the PDF and calls `convert_to_markdown` on a short-lived local MarkItDown MCP server over stdio. Only a host-built PDF data URI goes to this tool. The converter inherits a limited process environment and is absent from both model catalogs. A semaphore limits conversion to one process at a time. The parent checks the extracted Markdown against the 256 KiB text budget before making the existing publication call. Line references identify the extracted Markdown. The original filename and Discord message ID remain the source for citations, replacement, and removal.

The child stores a JSON object per guild in `.knownsphere_rag/<guild_id>.json`. Each filename maps to its UTF-8 text, Discord channel and message IDs, and a `note` flag that defaults to false on legacy rows. A typed entry uses `qa-<message_id>.md`. Each server can have 16 uploads and 64 typed notes. A note is limited to 4,096 characters and 32 passages. Identical typed notes reuse their first source. Only the host supplies those IDs. Filenames are keys and never form disk paths. The service rebuilds in-memory indexes on first access and evicts idle guilds using recency, a 16-guild target and a 256 MiB estimated allocation budget. A per-guild lock protects reads and writes. Publication becomes visible after the temporary file is renamed.

For a direct question, `answer_leviathan` calls the scoped `data-leviathan` tool with just the question and sends its results to `run_chat`. Only `data-leviathan`, `rag_sources` and `rag_read` are offered and accepted at dispatch. This path bypasses the memory router, history, attachment context, plan and quiz handling. The host requires a valid marker from the current attempt or returns a missing-evidence message. The agent cannot publish through these tools. The `data-leviathan list` request uses the read-only source catalog.

A direct addition uses only the latest typed payload or one validated attachment on that message. In a forum opening or comment, `open_forum_turn` handles it after the duplicate and cooldown checks, before model selection and title generation. Retries, forwards and webhooks cannot publish.

For guild and forum chat, `data_leviathan::is_server_question` checks only the latest typed text in `ChatScope::knowledge_query`. It recognizes explicit English and Vietnamese server questions, library references and questions about permission to post in a channel. Other turns skip document search, query embeddings, document instructions, tools and citation processing. The model cannot enable these tools by calling one directly. Prior replies, attachment contents and channel metadata do not affect the check.

A request to cite a rule without a new subject can reuse the same member's preceding server question. Guild replies use the validated reply chain, then requester history for this channel when enabled. Forum replies use message IDs and authors from the thread. The model receives the earlier question as untrusted context in place of past answers or the forum transcript. An unresolved subject prompts clarification. Named Data Leviathan searches stay independent of history.

After classifying any active quiz turn, the parent passes an eligible question to the scoped `rag_search`. Quiz submissions skip retrieval. The index maps words in filenames and passages to their occurrences. BM25 ranks matches within that guild. Paragraphs and long lines split into bodies of at most 1,000 characters. Numbered Markdown and text items start new passages when the document fits the passage budget. Short Markdown headings, lines beginning with `Q:` or `Question:`, or a CSV header can add up to 200 characters. The parent passes up to three distinct excerpts as untrusted JSON before the latest message. `DocumentLookup` reuses this initial result through retries. Follow-up searches belong only to the attempt that requested them.

Channel posting questions use the read-only library tools and require a valid citation. For adult-content posting questions, `data_leviathan::Topic` adds common NSFW labels to keyword search. Both keyword and vector rankings filter passages for relevant channel, access or content rules before selecting hits. The parent applies the same filter to follow-up tool results. `rag::Evidence` checks explicit rule numbers against the marked passages before rendering links.

When configured, two background workers build normalized embeddings in batches of 16. The child saves a binary cache per upload, bound to the endpoint, model, filename, upload ID and passage text. Jobs release the guild lock for HTTP and check their identity before saving. Search combines up to 24 candidates per ranking with reciprocal rank fusion. Missing, incompatible or unavailable vectors leave keyword search operational. Document reads have a three-second total budget including queue time.

Servers that have never published documents receive no automatic document message. After the first publication, an empty result on a server question tells the model it has no current evidence from documents. This also applies after the last removal, when previous answers might still mention old material. Each eligible turn allows four follow-up calls and up to twelve distinct passages per attempt. The host validates scope, supplies `guild_id` and collects evidence only from the current attempt. The memory router, grading, reports, titles, scheduled deliveries and button-only turns have no document tools.

The host resolves markers like `[[doc:K1]]` to `[K1]` with a filename, line range and link to the original upload message. Repeated reads of the same version and passage keep the same citation ID. For ordinary server questions where the model omits citations, up to three passages may appear as related documents when they share a word with the answer beyond the question. Retrieval leaves the stored user prompt unchanged. The final answer can contain document facts and links.

## Memory router

Members can ask KnownSphere to save a detail in their own words. Only an explicit request in the latest typed message can change long-term memory. Saved details follow that member across channels in the same server and survive `!knowsphere new`. The bot uses a saved reply language by default. A language requested for one answer takes precedence.

| What a member can say | Effect |
| --- | --- |
| `KnownSphere, remember my Atlas project has a working demo.` | Save Atlas and its latest progress. |
| `KnownSphere, update my saved progress on Atlas to “tests passing”.` | Replace the previous progress note on Atlas. |
| `KnownSphere, forget just the progress on Atlas.` | Keep the project name and clear its note. |
| `KnownSphere, forget my Atlas project.` | Remove Atlas and its progress. |
| `KnownSphere, remember my goal is to learn SQL and I know Rust.` | Save a learning goal and a skill. |
| `KnownSphere, remember I prefer replies in Vietnamese.` | Save the preferred reply language. |
| `KnownSphere, what do you remember about me?` | Show the current saved details in the channel. |

Removing a single detail changes the saved profile. It leaves recent chat history and Discord messages intact. Asking the bot to forget everything or turn memory off also clears that member's stored chat history in this server.

`route_memory` sends a standalone nickname request such as `Call me River` or `Gọi tôi là Mộc` directly through the scoped `memory_update` tool. The same validation and opt-out apply. For forum chat, `ChatPrompt::Forum` resolves the latest speaker label after loading the updated preferences. Earlier messages retain their original labels.

Other requests use a separate completion with `MEMORY_ROUTER_PROMPT` and the public memory tools. It reads at most six tool calls. `memory_forget` and `memory_off` set `skip_history`, and later calls in that batch are skipped. The router runs on the default model, using the same endpoint retry order. The client supplies the guild and user IDs so the model cannot address another member. A router failure still produces a chat reply, with a note that no memory action was confirmed.

Public tools and their effects:

| Tool | Effect |
| --- | --- |
| `memory_update` | Apply up to six changes together. If any change fails validation, the whole call fails. Memory off prevents saving. |
| `memory_status` | Return `enabled` and the stored preferences. |
| `memory_forget` | Delete preferences if memory is on. If it is off, keep it off. Erase this member's history in this guild. |
| `memory_off` | Store `enabled: false`, clear preferences, erase this member's history in this guild. |
| `memory_on` | Allow saving again. An empty preference row is removed. |

Internal tools:

| Tool | Effect |
| --- | --- |
| `memory_context` | Preferences and channel history, or empties when memory is off. |
| `conversation_append` | Push a user/assistant pair. Refuses while memory is off. |
| `conversation_reset` | Drop one channel's history and quiz state. Used by the `new` command. |
| `quiz_context` | Read the member's current attempt and look up a reply by Discord message ID. |
| `quiz_commit` | Record an accepted turn and its rendered reply. |

`reset_member` drops keys of the form `{guild}:{channel}:{user}` for that guild and user only.

## Stores

Both files are pretty-printed JSON objects with a trailing newline. A missing file loads as empty. A file that is not a JSON object is logged and treated as empty. The next successful mutation rewrites it. Individual bad rows are skipped.

`CONVERSATION_STORE_PATH` defaults to `.knownsphere_conversations.json`. Keys are `{guild}:{channel}:{user}`. Each row can contain `requester_only_history`, `history` and `quiz`. New turns go into `requester_only_history`. Only that field can supply history to `memory_context`. Older arrays and legacy `history` fields may contain unverified quotes. They stay on disk under `history` when the row is rewritten. Appending new turns and saving quizzes never promotes them. Reset, forget and opt-out still erase both histories within their usual scopes.

Each history is an array of alternating `user` and `assistant` messages with non-empty content. Odd lengths and role mismatches drop that history. On load, only the newest 10 messages in each array are kept. The quiz journal keeps the active attempt and rendered replies indexed by Discord message ID. Attempts started while memory was off stay in the child process's RAM, even if the member re-enables memory during the attempt.

`MEMORY_STORE_PATH` defaults to `.knownsphere_memories.json`. Keys are `{guild}:{user}` of decimal snowflakes. Each value has `enabled`, `preferences` and an optional `summary_after_ms`. Missing `preferences` is allowed so an older `{enabled:false}` file still opts the member out. Absence of a row means memory is on. Forgetting or changing opt-out records a cutoff so later forum backfill skips requests at or before that time and their bot replies.

The MCP child owns `.knownsphere_forum_summaries.json`. Its private `knowsphere/forum_summary` requests run in order with member memory operations. The store keys each thread by ID and checks the guild, forum and activation time. Each summary has a pagination cursor and source IDs, contributor IDs, request IDs and fingerprints. The child checks eligibility before summarization and again on commit. Erasure invalidates all summaries containing the contributor in that guild. Source changes invalidate outstanding writes.

### Preference limits

| Field | Actions | Max |
| --- | --- | --- |
| `nickname` | set, remove | 40 characters |
| `pronouns` | set, remove | 50 |
| `interest` | add, remove | 80 each, at most 10, case-insensitive uniqueness |
| `reply_style` | set, remove | 120 |
| `preferred_language` | set, remove | 40 |
| `skill` | add, remove | 80 each, at most 10 |
| `learning_goal` | add, remove | 120 each, at most 5 |
| `project` | add, remove | 80 per name, at most 5 projects |
| `project_progress` | set, remove | 200 per note, one per project |

The new fields are optional. Existing JSON files need no migration. Lists use case-insensitive matching and preserve the first spelling. A change that would exceed a list limit fails without evicting another item. The store keeps `skills` and `learning_goals` as string arrays and `projects` as an array of objects with a `name` and optional `progress`.

For a `project` change, pass the project name in `value`. Adding an existing project keeps its progress. For `project_progress`, pass the name in `project` and the new note in `value`. Setting progress creates the project if needed. Removing progress requires only the name in `project` alongside the field and action.

`validate_memory_value` checks both saved files and incoming updates. It rejects empty strings, control characters, URLs, mentions, five-digit runs, common credential assignments and sensitive terms. Name and progress text go through the same checks.

## Chat tools

`skills::tool_definitions` is appended to `tools/list`. `chat_tools_from_available` exposes every tool whose name is not in `MEMORY_TOOLS`. Current skill tools:

| Tool | Source | Notes |
| --- | --- | --- |
| `weather` | Open-Meteo geocoding and forecast | City required. Optional `day` (`today`, `tomorrow`, or `YYYY-MM-DD`) and `hour` (0–23, requires `day`). Seven daily rows. Clothing notes and a planning note. Not an official warning. |
| `quote` | `https://dumbapis.com/quote` or `/daily/quote` | `kind` is `random` (default) or `daily`. No topic filter. Text capped at 800 characters. |
| `current_time` | Local clock | UTC RFC 3339, unix seconds, and a Discord `<t:unix:F>` timestamp. |
| `data-leviathan` | Community Q&A | The same scoped search as `rag_search`, used directly on named requests. |
| `rag_search` | Published guild documents | Required query, optional exact filename and a limit of 1–5 hits. Defaults to three. |
| `rag_sources` | Published guild documents | Filenames, Q&A titles, version IDs, links and passage counts. |
| `rag_read` | Published guild documents | Current source ID and a one-based passage number. Returns 1–3 consecutive passages. |
| `calculate` | `calculator::evaluate` | `+ - * /`, parentheses, decimals, scientific notation, leading signs, and postfix factorial `!`. Length 1–200. Rejects non-finite results, division by zero, and factorial of a negative integer. |
| `plot` | Matplotlib PNG in the Docker image | `kind` is `line` (default), `bar`, or `scatter`. One to three series (a bar chart takes one), each 1–30 finite points. Or an expression in `x` with `x_min` and `x_max`, sampled 2–30 times (default 21). `x!` is factorial, extended with the gamma function between integers. Python only receives the sampled points. The bot attaches `plot.png` and the model writes a caption. Without `python3` and matplotlib the tool returns "The chart renderer is unavailable." |
| `roll_dice` | `OsRng` | `count` 1–20 (default 1), `sides` 2–1000 (default 6), `modifier` −1000..1000 (default 0). |
| `define_word` | `api.dictionaryapi.dev` | English word, 1–60 letters plus space, hyphen, or apostrophe. Up to five definitions. |
| `search_encyclopedia` | English Wikipedia API | Query 2–120 characters. Up to three intro extracts. User-Agent `KnownSphereBot/{version}`. |
| `web_search` | OpenAI Responses `web_search` on the current endpoint | Query 2–200 characters. Up to five `https` links and a short summary. Explicit citations have priority over other consulted pages. One web-backed action per reply, shared with `research`. The parent posts to `/responses` with that attempt's key and model. |
| `research` | Two calls to that same OpenAI Responses `web_search` | `question` is 2–300 characters. `queries` is exactly two different queries of 2–200 characters. The parent runs them in parallel. Findings are data. The source footer keeps up to eight unique `https` links, prioritizes citations from both searches, and adds links missing from the reply. |
| `export_file` | Local Markdown bundle | One `.md` attachment. Parts are `excel` (a table plus a CSV block), `markdown`, `text`, or `code`, at most 8. The file follows the requested text, up to 8 MiB, and is not clipped to the Discord message limit. A single markdown part is the file body. |
| `plan` | Local Markdown plan | One `.md` attachment on the turn after the member answers the opening `/plan` question. Requires `filename`, the member's stated `intention`, `roast` (one short focus line in their words, at most 300 characters), and `steps`. The file is a plan heading, that intention, that focus, then the steps. The same 8 MiB cap as `export_file`. |
| `plan_ask` | Local question | Used for a `/plan` question. `question` is 1–300 characters. `options` is 1–8 choices written for this question, each 1–75 characters, with no custom entry. The bot numbers them as `1: option` and adds custom input last. `input` is `choices`, `date`, `number`, `time`, `text`, `paragraph`, `url`, `duration`, or `form`. A single free answer keeps those choices and the last button opens that form. `form` takes `fields`, 1–5 objects with a label and one of `date`, `number`, `time`, `text`, `paragraph`, `url`, or `duration`. A repeated question is rejected. After three questions, the tool is removed and the file is written. |
| `channel_context` | Discord channel object, resolved by the parent | Name, kind, topic, and `age_restricted`. The parent injects the arguments. Threads use the parent channel's age-restricted flag. The model schema has no fields. |
| `schedule_create` | Parent schedule store | Up to eight schedules per member per server. Choose once, daily, weekdays (Monday through Friday), or weekly with a weekday. Use one IANA time zone or fixed UTC offset. The default is `SCHEDULE_UTC_OFFSET` (default `+00:00`). |
| `schedule_edit` | Parent schedule store | Edit by ID in the original channel. Omitted fields stay unchanged. A time-only edit on a one-time reminder keeps its original local date. A new offset replaces a named zone and vice versa. |
| `schedule_list` | Parent schedule store | Shows this member's schedules in the server and up to ten recent delivery attempts in this channel. Entries from other channels carry `other_channel: true` and only the ID and timing. |
| `schedule_cancel` | Parent schedule store | Cancels a schedule by ID for this member in this server, including from a different channel. |

Scheduled prompts can use weather, quotes, time, arithmetic, dice, definitions, encyclopedia searches, channel context, and one `web_search` with citations. The parent checks this list both when offering tools to the model and when handling a tool call.

The parent stages schedule changes until the chat attempt succeeds. It stores schedules and the latest 1,024 delivery attempts in `.knownsphere_schedules.json`. Each attempt records the schedule and owner IDs, channel, timestamp, and status (`sent`, `retrying`, or `failed`). History excludes the reminder text. A failed occurrence gets up to two retries, one minute apart.

Named zones such as `America/New_York` use Jiff and the host's zoneinfo database. The Docker image installs `tzdata`. Windows builds bundle the time-zone database. Recurring schedules follow the local clock. A skipped time moves forward by the size of the gap for that occurrence. A repeated time runs once at the first occurrence.

Skill HTTP calls time out after 10 seconds. Web search on the current chat endpoint has a separate 60-second timeout by default. Set `WEB_SEARCH_TIMEOUT_SECONDS` to a whole number from 1 to 300 to change it. Each chat attempt uses a 90-second read budget plus 10 seconds of client timeout. The router and forum titles use 30 seconds per attempt. The forum conversation check has a separate three-second total timeout. The MCP client allows 30 seconds for each RPC after a tool slot becomes available.

### Research evidence

Research starts both queries in parallel and counts as one web search for the reply. Once one query returns usable sources, the bot waits up to five more seconds for the other, within its original timeout. A failed or empty search leaves the other query its full time. If only one succeeds, the reply includes its sources and a note that cross-checking was limited.

Research compares the two queries after normalizing case and whitespace. When a search has direct citations, its findings keep those links and drop pages that were only consulted. The model sees the number of successful searches, searches with citations, and distinct cited hosts. The host flags different figures in otherwise matching single-number sentences. The model checks dates, scope, and meaning before discussing disagreements. Neither a host count nor a missing conflict flag establishes that a claim is correct.

### Tool monitoring

Filter stderr for JSON records with `event` equal to `chat_tool`. Each record contains the catalog tool name, outcome, elapsed time and running mean in microseconds, call counts, and success rate. The rate is the fraction of calls that fully succeeded. Research with only one usable search counts as partial. A rejected call counts as an error. Unrecognized tool names share the `unknown` counter. The records omit arguments, results, error messages, and member IDs.

Counters reset on process restart. Timing covers dispatch and tool execution, including any wait for MCP. For `quiz_action`, it measures local parsing and validation after the model responds. These measurements exclude model generation of the chat reply and Discord delivery. Use schedule history to check whether a scheduled message arrived.

## Forum mode

Operator steps live in `docs/forum-chat.md`. Runtime behavior:

- `parse_model_tags` orders `FORUM_MODELS` first, then appends `OPENAI_MODEL` unless it is already present (ASCII case-insensitive). Each requested name is 1–128 characters. `.` and `-` match. A unique longer catalog id matches when it continues after that name with a hyphen. `forum_tags` registers one Discord tag per endpoint that lists that model. The tag is `provider/model`, shortened to at most 20 characters. The shortener drops a leading word shared with the provider and a trailing date (`YYYYMMDD` or `YYYY-MM-DD`). If the name still does not fit, a hyphenated provider keeps the part after the first hyphen, then hyphens leave the model, then leading model words drop. A taken name gains a numeric ending. The selected value stays the full `provider/model`. The expanded list cannot exceed 20 tags.
- Startup replaces the forum's available tags with the environment list. Tags that are not in that list are deleted. When the names already match in that order, the existing tag ids stay. Discord's 20-tag channel limit is checked before the edit.
- `selected_model` walks that tag order against the post's applied tags. Several model tags resolve to the earliest one. No model tag selects the default `provider/model`, and the bot adds that tag when the post has fewer than five applied tags. The first answer calls only that selected pair and stores it under `forum:{thread}` in `.knownsphere_model_locks.json`. Later comments use the stored pair and leave the post's tags as they are. Change model replaces the stored pair. The memory router and titles still use the default model's attempt list (`attempts()`, a bare name). A bare model name still walks every endpoint that lists it, then the same fallback. `FALLBACK_MODEL` replaces that other-model walk with its `provider/model` pair.
- A thread is eligible when it is a public thread under the configured forum and its snowflake timestamp is at least `activated_at_ms`. The timestamp is `(id >> 22) + 1_420_070_400_000`.
- `.knownsphere_forum_state.json` stores `forum_id`, `activated_at_ms`, `titled_threads` and `paused_threads`. Older files default to no pauses. The same forum id retains the activation time, titles and pauses across restarts. A different forum id starts a new cutoff with both sets empty. Posts older than the cutoff are never enrolled.
- The opening post gets an automatic answer. For a new comment, `open_forum_turn` checks the audience under the thread lock before cooldown, typing, quiz or memory access, attachment downloads and answer generation. A mention of KnownSphere, a direct reply to it, a configured wake name or a direct Data Leviathan request resumes the thread. Other comments in a paused thread are silent. Authorized controls, retries and model changes still work without clearing the pause.
- A direct reply to another human or a leading mention of another member triggers a pause before the starter and history lookups. This includes sticker-only replies. Self-replies, other bots and role mentions do not trigger it. System events such as pin notifications cannot pause or resume a thread.
- For unclear text, `classification_input` looks for another human among the five preceding text messages, excluding other bots and operational replies. Only then does the first default model receive a single check with the latest message and that window in chronological order, clipped to 1,000 characters per message. The check has a three-second total timeout, no retry, no tools, no memory and no attachments. Only `MEMBER_CHAT` pauses the thread. `BOT_REQUEST`, invalid output and failures continue to the normal answer path.
- The transition into a pause records the thread id and attempts one 😡 reaction without text. Failure to react is logged and leaves the pause in place. Resuming keeps the selected model and rebuilds the usual shared context, including visible messages exchanged during the pause. The bot answers only the new request.
- A forum answer requires text, attachments, or both. KnownSphere downloads attachments from the Discord CDN. Each request includes up to 4 images, 2 PDFs and 4 text files, preferring newer messages. The 12 MiB document budget covers PDFs up to 8 MiB each and text files up to 256 KiB each. Text is clipped to 8,000 characters and labeled untrusted data. Unsupported files are named in the transcript. Plain text stays a string content field.
- Forum images use a separate budget based on [OpenAI's vision input requirements](https://developers.openai.com/api/docs/guides/images-vision#image-input-requirements). Of the 512 MB request limit, KnownSphere reserves 32 MB for documents, text, tools and JSON. It splits the rest among the selected images, accounting for base64 expansion. PNG, JPEG and WebP use `image_url` data URLs. GIFs use the first frame as a still PNG. PDFs use `file` parts. Discord CDN URLs stay out of the request. Other providers may have smaller limits.
- The memory router sees only the member's typed text. An attachment-only message does not run the router. File bytes are not a memory request.
- History includes the starter, an optional summary and recent messages within 20 messages and 16,000 characters. The current request is separate. Text-file bodies count toward the character cap. Image and PDF bytes have separate budgets. Messages with only an attachment stay eligible. Bot replies follow their questions. Other bots and operational replies are excluded by `forum::visible_to_context`.
- When history fills, chat and plan continuations keep about ten recent messages and merge older text into an untrusted summary of up to 2,000 characters. The selected pair makes at most one tool-free summary call per turn with a ten-second timeout. Older pages are processed over later replies. Retries cannot advance coverage. After reconnect or restart, the bot verifies covered sources before reuse. Summary failures fall back to the starter and bounded recent history.
- An opening post with no text is titled from its attachment names, without a model call.
- The channel cache remembers eligibility for up to 2048 channel ids, then clears. On a cache miss, a persisted pause in the configured forum establishes eligibility even when Discord is unavailable.
- After the first answer, when the opening message has text, the default model writes a title (80 characters, one line, surrounding quotes and a leading `Title:` removed). The thread id is recorded so later messages do not rename it. Title failure is logged and does not fail the answer.
- The first answer calls only the thread's selected `provider/model`. Later comments reuse the stored `forum:{thread}` pair. Editing model tags after that answer leaves the model as it is. The reply ends with `provider/model`. Pressing Change model posts another answer with the picked `provider/model`, stores that pair, and does not change the post's tags. Title generation and the memory router stay on the default model's attempt list. The title stays plain text.

## Configuration

`Config::load` reads the environment. dotenvy loads `.env` from the working directory and ignores a missing file.

| Variable | Required | Default |
| --- | --- | --- |
| `DISCORD_TOKEN` | yes | |
| `ENDPOINTS_CONFIG` | no | `endpoints.json` when that file exists; otherwise the `OPENAI_*` variables |
| `OPENAI_API_KEY` | yes, unless the JSON config supplies keys | |
| `OPENAI_MODEL` | no | `gpt-4o-mini`, or the first listed model when the JSON config is used and this variable is unset |
| `FALLBACK_MODEL` | no | the other configured models, up to four attempts |
| `WEB_SEARCH_TIMEOUT_SECONDS` | no | `60` for a single search or each parallel research query |
| `OPENAI_API_BASE_URL` | no | `https://api.openai.com/v1` |
| `OPENAI_BASE_URL` | no | fallback if `OPENAI_API_BASE_URL` is unset |
| `OPENAI_PROVIDER` | no | host label, used only for the single env endpoint |
| `COMMAND_PREFIX` | no | `!knowsphere` |
| `WAKE_NAMES` | no | `KnownSphere,TransGPT` |
| `FORUM_TYPE_CHANNEL` | no | unset disables forum mode |
| `FORUM_MODELS` | no | only the default model tag |
| `CONVERSATION_STORE_PATH` | no | `.knownsphere_conversations.json` (MCP child) |
| `MEMORY_STORE_PATH` | no | `.knownsphere_memories.json` (MCP child) |
| `RAG_EMBEDDING_URL` | no | Unset disables embeddings. Set the full local endpoint URL and a model together. |
| `RAG_EMBEDDING_MODEL` | no | Local embedding model name, unset by default |
| `RAG_MIN_SIMILARITY` | no | `0.60` minimum cosine similarity, above 0 and at most 1 |

`endpoints.json`, or the file named by `ENDPOINTS_CONFIG`, lists ordered endpoints. `endpoints.example.json` is the shape. Each endpoint has `name`, `base_url`, `models`, and exactly one of `api_key` or `api_key_env`. Names are 1–40 letters, digits, dots, underscores, or hyphens. Model ids are 1–128 visible ASCII characters without spaces. At most 8 endpoints and 64 models each. A base URL that already ends in `/chat/completions` is used as-is. Any other base gains that suffix. The API key is sent as a bearer token. When `OPENAI_MODEL` is set, that model must be listed and becomes the default. When the file is absent, one endpoint is built from the `OPENAI_*` variables, and its provider name is `OPENAI_PROVIDER` or the host label (`api.openai.com` becomes `openai`). Each forum model must be listed on some endpoint. Its tag is `provider/model`, shortened to at most 20 characters. A chat answer calls one `provider/model` and does not walk other endpoints. A bare model name still continues on the endpoint named `openai`, then that endpoint's other models. `FALLBACK_MODEL` must be a listed `provider/model` pair and replaces those other models.

Docker uses `/data` as its working directory. The supplied `compose.yaml` sets `ENDPOINTS_CONFIG=/etc/knowsphere/endpoints.json` and mounts `./endpoints.json` from the host read-only there. This keeps the endpoint file separate from the persistent `/data` volume. See the [Compose setup and recovery steps](README.md#docker-compose).

HTTP 401, 403, 404, and 429 map to a one-line hint; other failures stay generic. Response bodies are not shown to the member. A single failed attempt returns that hint. When more than one attempt was tried, the member sees `Every configured endpoint failed. Last error: ...`. Startup logs the attempt labels and no keys.

### Image generation

Add the optional `image_generation` section from `endpoints.example.json` alongside `endpoints` in the active JSON config. Set the environment variable named by `image_generation.api_key_env` to an OpenAI key with GPT Image 2.6 Sunburst access and restart the bot. Remove the section or unset its key and restart to disable image generation. The bot needs Discord's **Embed Links** and **Attach Files** permissions in the channels where members use it.

Photo analysis, edits, and new images all use that key. If OpenAI returns HTTP 401 with `expired_secret_key`, create a replacement in [OpenAI project settings](https://platform.openai.com/api-keys) and update the variable in `.env` (`OPENAI_IMAGE_API_KEY` in the example). With Docker Compose, run `docker compose up -d --force-recreate knowsphere` to load the new value. A plain container restart keeps the old environment. Ask for the image again to get a fresh confirmation.

An addressed guild chat message or a message in an eligible forum thread can ask for a new image. KnownSphere previews the prompt and gives the requester five minutes to press **Generate**. A confirmation sends the previewed text in one OpenAI Images API request for one PNG. The bot replaces the confirmation with the image or a short error. A new generation requires a new confirmation.

To retouch a photo, attach one PNG, JPEG, or WebP and ask KnownSphere to retouch it. You can also reply directly to a photo in your own verified exchange with KnownSphere in that channel. An eligible forum thread uses its shared context. The requester has five minutes to review the source filename and press **Retouch**. GPT-6.2 Sol analyzes the photo at `xhigh` reasoning effort and drafts an edit prompt, then GPT Image 2.6 Sunburst edits the same photo at `max` quality. The key configured in `image_generation.api_key_env` needs access to both models. The retouched PNG appears in the confirmation reply.

For a reference-style retouch, attach the original first and the style reference second, or reply directly to the original and attach the style reference. Ask KnownSphere to retouch the original using the reference and describe the desired changes. Review both filenames before pressing **Retouch**. Both images go to GPT-6.2 Sol for analysis and to Sunburst for the edit.

[OpenAI image edits](https://developers.openai.com/api/reference/python/resources/images/methods/edit) require each image to be smaller than 50 MB. KnownSphere prepares the source and reference separately. Files that fit keep their original bytes. For larger files, the bot re-encodes a copy locally using high-quality JPEG or PNG for transparency. It preserves orientation and scales proportionally without cropping when needed. Both forum vision and retouch preparation keep each image within 30,000 patches of 32 × 32 pixels, counting partial patches. The local download guard is 512 MiB per original. Conversion limits decoded pixels to 256 MiB and each input dimension to 131,072 pixels.

The bot accepts a retouched PNG up to 24 MiB. It saves the original before preparing the Discord attachment. If the original exceeds the interaction's attachment limit, the bot makes a smaller PNG preview locally and labels it as a preview. The edit runs only once. If the preview or upload fails after the original was saved, the requester can still export it.

Within 24 hours, the member who requested the retouch can press **Export ZIP** on the result for a private download. A direct reply to the result with `export zip` or `export to zip` posts the ZIP in the same channel. A leading bot mention is optional. Both methods check the guild, channel, result message and requester. They work after a restart and use the saved PNG without calling the model.

The ZIP contains one `retouched-photo.png` entry with the original Sunburst output. When the ZIP exceeds the button interaction's file limit or Discord rejects a large ZIP for size, the bot sends numbered parts of up to 8 MiB in one reply. Download every part into one folder and open `retouched-photo.zip.001` with 7-Zip. An old “The generated image was too large to attach to Discord” reply has no saved original. Ask for a new retouch in that case.

In the logs, a successful `chat_tool` event with `stage=confirmation_required` means the image request is waiting for the member. After confirmation, `retouch_result` reports the outcome and whether the original was saved. The separate `retouch_zip` event reports a download attempt. A successful upload logs `delivered` or `delivered_in_parts`. These events omit member identifiers, filenames, and image content.

#### Retouch audit

After the requester presses **Retouch**, the bot saves each valid input as it downloads it, before analysis and editing. This includes the source photo and any style reference, in their original formats with embedded metadata intact. An edit failure can leave the inputs available for review. An unconfirmed request or a plain **Generate** request creates no retouch audit files.

Operators with host access can find the files in `.knownsphere_retouch_exports/` under the bot's working directory. In Docker this is `/data/.knownsphere_retouch_exports/` on the persistent volume. Match the ID of the bot's confirmation message, which becomes the result message, to the third number in `<guild_id>-<channel_id>-<result_message_id>-<requester_id>`.

| Filename suffix | Contents |
| --- | --- |
| `.source.jpg`, `.source.png`, `.source.webp` | Source photo |
| `.reference.jpg`, `.reference.png`, `.reference.webp` | Optional style reference |
| `.png` | Full retouched image, the only file included in the member's ZIP |
| `.audit.json` | Guild, channel, requester, request and result message IDs, Unix time in seconds, and outcome |

An outcome of `delivered` includes a preview. Other outcomes are `upload_unconfirmed`, `preview_failed`, `result_too_large`, and `processing_failed`. The audit record omits prompts, source filenames, download URLs and response bodies. Storage errors go to stderr and do not prevent an otherwise usable edit.

Keep the directory private to the bot and its operators. On Unix the bot creates it with mode `0700` and files with mode `0600`. Each file expires 24 hours after it was saved. Exporting does not extend that window. Cleanup runs at startup and every minute while the bot runs. This cleanup applies only to local files. Discord messages and attachments follow Discord's own retention.

## Packaging

`Dockerfile` builds with `rust:1.94-bookworm` and `cargo build --release --locked`, then copies the binary onto `debian:bookworm-slim`. The image installs CA certificates, Python 3, matplotlib, and DejaVu fonts, creates user `knowsphere` (uid 10001, home `/data`), and sets both store paths under `/data`. `MPLBACKEND` is `Agg`. The volume is `/data`. `.dockerignore` sends only the manifest, lockfile, Dockerfile, and `src/`. The chart script is compiled into the binary from `src/plot.py`.

`.github/workflows/build.yml` on `main` runs fmt, clippy (`-D warnings`), and `cargo test --locked`. Pushes also build Windows and macOS release artifacts and push `ghcr.io/<repo>:main` and `:sha-<commit>`.

Git ignores `.env`, `endpoints.json`, the bot's JSON state files, `.knownsphere_rag/`, `.knownsphere_retouch_exports/`, `*.json.tmp`, and `target/`.
