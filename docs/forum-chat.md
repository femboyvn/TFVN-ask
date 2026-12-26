# Forum chat setup

Set `FORUM_TYPE_CHANNEL` in `.env` to the numeric ID of a Discord **Forum** channel:

```dotenv
FORUM_TYPE_CHANNEL=123456789012345678
OPENAI_MODEL=gpt-6-ultra
FORUM_MODELS=claude-opus-5.5
```

`FORUM_TYPE_CHANNEL` is optional. When it is absent, the bot keeps its existing command, mention, wake-name, and reply behavior. When present, the bot checks that it can access the channel and that it is a Forum channel before starting. The bot adds one tag for each endpoint that lists `OPENAI_MODEL`, and one tag for each endpoint that lists a comma-separated model ID in `FORUM_MODELS`. A tag is `provider/model`, for example `openai/gpt-4o-mini` or `backup/gpt-4o-mini`. Discord keeps the visible name to 20 characters. A longer label drops a repeated provider word and a trailing date (`YYYYMMDD` or `YYYY-MM-DD`): `claude/claude-opus-5-5` is shown as `claude/opus-5-5`, and `openai-pro/gpt-5.2-2025-12-11` is shown as `openai-pro/gpt-5.2`. If that is still too long, a hyphenated provider keeps the text after the first hyphen (`openai-pro/gpt-5.2-pro` is shown as `pro/gpt-5.2-pro`), then hyphens come out of the model, then leading model words drop. A name already in use gains a number at the end. The answer still ends with the full model id. A forum model may use `.` or `-`, and a short name selects one longer catalog id when that match is unique. The example model IDs are placeholders. List every model on an endpoint in `endpoints.json` (see `endpoints.example.json`). When that file is absent, every forum model uses `OPENAI_API_BASE_URL` and `OPENAI_API_KEY`, and the tag uses that endpoint's provider name. A reply ends with `provider/model`, showing which model answered. The first answer calls only the selected `provider/model`. Later comments in that post stay on that pair until someone presses Change model. Title generation and the memory router still use the default model's attempt list. The first answer message also has a 🔄 reaction and a Change model button. The member who wrote the post or comment can add that reaction once to ask for another answer. The next try is the 🔄 on that new answer. **Change model** opens a private menu for the member who asked. The new answer appears in the thread. Later comments use that model, and the post's tags stay unchanged. `FORUM_MODELS` may be omitted for a single-model forum.

On startup, the bot deletes the forum's tags and registers the model tags from the environment, in that order. When those names are already the only tags and they are in the same order, the existing tag ids stay. Discord allows at most 20 forum tags, with names of at most 20 characters. Give the bot **View Channel**, **Read Message History**, **Send Messages in Threads**, **Manage Threads**, **Manage Channels**, and **Add Reactions** permissions for the forum. Enable the **Message Content** privileged intent in the Discord developer portal; the bot already requests this gateway intent.

Members start a chat by making a new forum post with any title. The opening message can be text, images, files, or a mix of those. A new post whose opening message starts with `/plan` asks one question that follows from that post. The question is a numbered list, `1: …`, `2: …`, and custom input last. A date, number, time, link, duration, short answer, or longer note keeps those choices and adds a button that opens a form. Several facts open one form with up to five fields. Picking a number or custom input continues that post, and the bot shows typing while the next reply is prepared. An empty model reply is tried again on the same model. If the choices, chart, or file were already prepared, that result is sent. Otherwise the same model is tried on the next endpoint that lists it. That error has Try again, which repeats the choice. After that answer, the next reply asks another question only when something important is still unknown. It does not ask the same question again. When the answer is enough, or after three questions, the next reply attaches the Markdown plan. A later comment in the post follows the same rule. To request changes, reply directly to the message with the finished plan. The bot reads that version and attaches a revised Markdown file. They can select model tags to choose the model for that post. If several model tags are selected, the bot uses the earliest tag in `FORUM_MODELS` order, and within one model the endpoint order from the config, regardless of the tags' order in Discord. `OPENAI_MODEL` has the lowest priority unless it is also listed in `FORUM_MODELS`. If no model tag is selected, the bot adds the default `provider/model` tag and uses that pair. The bot comments with an answer and then replaces the post title with a short summary. Any member can continue the chat while the post is active. A comment can include text, images, and files. Later comments keep the model from the first successful answer. Editing the model tags after that answer leaves the model as it is. Existing posts in the forum are not enrolled; the bot records the first activation time in `.knownsphere_forum_state.json`, so eligible posts continue working after restarts. Changing `FORUM_TYPE_CHANNEL` starts a new activation time for the newly configured forum.

## When members talk to each other

KnownSphere answers the opening post automatically. Each post has its own shared conversation. The bot handles comments in order and applies the 8-second cooldown separately to each member in each post.

When a member replies directly to another person or starts a comment by mentioning them, KnownSphere reacts once with 😡 and pauses that post. It sends no text. A reply containing only a sticker counts too. Self-replies, other bots and role mentions do not trigger a pause. Pinning a message leaves the pause unchanged. If Discord denies the reaction, the bot logs the failure and stays paused. Check **Add Reactions** if the emoji is missing.

For an unclear comment, KnownSphere checks whether another person has spoken in the preceding five text messages. If so, the default model sees those messages and the new text, up to 1,000 characters each, to decide who is being addressed. The check uses no attachments, tools or saved memory. If the model is uncertain, returns an invalid answer or takes longer than three seconds, the usual answer path continues.

**To resume**, any member can mention KnownSphere, reply directly to one of its messages, start a message with a configured wake name or ask Data Leviathan directly. For example, after two members discuss an explanation, either can ask `KnownSphere, is that explanation correct?` An explicit invitation takes priority even when replying to another member.

A pause lasts until someone invites the bot back, including across restarts. During the pause, ordinary comments cause no further AI checks, reactions, answers, attachment downloads, memory changes or cooldowns. The bot keeps the selected model and answers only the new request. Messages and attachments shared during the pause can still appear in later answers under the usual context limits. Authorized buttons, quiz controls, 🔄 retries and **Change model** remain available without resuming automatic replies. Reminders and prompts that members scheduled earlier still run at the requested time.

The bot records paused post IDs in `paused_threads` in `.knownsphere_forum_state.json`. Existing files need no migration. Changing the configured forum starts with a fresh activation time and no paused posts.

## Outside eligible posts

In text channels, other threads and posts older than the activation time, KnownSphere responds to commands, mentions, direct replies, wake names and explicit Data Leviathan requests. It ignores ordinary member conversation and runs no conversation classifier. A reply can bring in your earlier requests to KnownSphere and its verified replies to you. To revise a plan or retouch a previously shared photo, reply to a message from your own exchange with the bot. You can also attach a photo directly to your request.

`summarize`, `actions` and `decisions` use only your messages to KnownSphere from the preceding 100 messages in the channel. The optional count selects up to that many matching messages. Older saved history remains on disk but is excluded from model context because it may contain other members' text. Saved preferences and opt-outs still apply.

## Server documents

Ask `Data Leviathan, how do I join?` or `find the event schedule in Data Leviathan` without a bot mention. These [community Q&A requests](rag.md#community-qa) use only the latest question and published server sources. The bot replies in the thread with citations or says it couldn’t verify an answer. It can list the available sources with `data-leviathan list`.

The server owner or an administrator can [publish for the whole server](../README.md#server-documents) in the opening post or a comment. Send `Add to Data Leviathan: <text>` or attach one PDF, Markdown, text or CSV file to the same message as `Add this to Data Leviathan` or `Thêm cái này vào Data Leviathan cho tôi được không?`. Wait for the confirmation in the thread. No model selection is needed.

For a [PDF import](rag.md#pdf-imports), attach one text-based PDF up to 8 MiB. The bot uses MarkItDown MCP locally and keeps the extracted Markdown under the original filename. Citations link to the published message.

Ordinary attachments stay in the thread's context. To publish a file from an earlier message, attach it again with the request. Use prefix commands such as `!knowsphere rag remove` outside eligible forum threads.

For an ordinary forum question, ask about the server or permission to post in a channel. Try `What are this server's rules?` or `Mình đăng ảnh lên kênh chat chung được không?`. To request a citation, reply to the answer with `Thử trích dẫn luật server xem nào`. The bot can use your earlier question in that thread even with memory off. It skips other members’ questions and previous answers when resolving the topic.

KnownSphere checks each comment separately. A previous discussion about rules or an attached file cannot turn on document search for a new request to retouch a photo.

Members can see answers even when they cannot open the original upload channel. Citation links still require access to that channel. See the [RAG operator guide](rag.md) for optional local embeddings and data handling.

## Practice quizzes and review sheets

Ask KnownSphere to review a subject in a forum post or comment. Open the review question in the bot's Discord dropdown and select **Practice quiz**, **Concise review sheet**, or **Work through my questions**. You can also type your choice. A review sheet covers key concepts, examples, and common mistakes. If you already know which format you want, say so in your request. For example, ask for seven practice questions on Private Pilot Licence weather and airspace, and mention your level or preparation. KnownSphere asks up to five setup questions when it needs more detail. The default quiz has five questions and mixes multiple choice with short answers.

Press **Open quiz** to answer in a private Discord view. Pick multiple-choice answers from a dropdown and use **Write answer** for short responses. Use **Previous** and **Next** to revisit questions and change answers. KnownSphere grades automatically when every question has an answer. **Grade answered** scores a partial submission and lists the skipped numbers. Reopen the quiz to continue or see your grade. If you no longer have the quiz reply, say `resume quiz` to get another launcher for the active attempt.

You can also send numbered replies such as `1. B` and `2. Your answer`, one per line. For multiple choice, use the option letter or the full option text. Send a number again to revise that answer, or ask to “grade what I have” for a partial grade. The bot checks whether a numbered list is a quiz submission before saving it. Requests for hints leave your existing answers in place. The answer key stays private while you are answering.

If you enter an invalid choice, the bot explains which letters are available and keeps the valid answers in your message. Type `quiz progress` to share the number answered or your latest score in this channel. After grading, type `retry missed` to practice only the questions you answered incorrectly. Skipped questions stay out of the retry. Questions are renumbered starting at 1. The original grade remains available from its original launcher.

Each member has their own attempt in the thread. Use the same thread to pick up an unfinished quiz after a restart. With memory off, the attempt and any retries last until the bot restarts. Asking KnownSphere to forget your memory or turn memory off clears your quizzes in that server. In guild text chat, address the bot to continue a quiz. The existing `new` command clears the quiz in that channel along with the conversation.

The 🔄 reaction replays the recorded quiz reply. **Change model** on a quiz reply selects the model for the next turn and preserves the issued questions.

Posts follow the forum channel's age-restricted setting. An age-restricted forum allows adult replies in every post. A forum that is not age-restricted keeps adult conversation closed. Sexual content about minors is refused in both.

## Long conversations

KnownSphere automatically condenses older discussion when shared history would exceed 20 messages or 16,000 characters. It keeps the opening post, a summary of up to 2,000 characters and about ten recent messages in their original wording when space permits. It adds new messages until history fills up again. Your latest request stays separate. No summary is posted and no Discord messages are modified. Start a new post for a fresh conversation.

The thread's selected model makes at most one extra call per reply to summarize earlier goals, decisions, corrections and open questions. It receives text and attachment labels only. Long posts can take several replies to catch up as the bot reads older messages in pages of 100. If a summary fails or the model takes longer than ten seconds, the bot answers with its usual limited history. A pause stops compaction. Visible discussion during the pause can be included after the bot is invited back.

The bot saves summaries and source metadata in `.knownsphere_forum_summaries.json` in its working directory (under `/data` in Docker). Restrict access to this file like the other bot stores. The bot checks saved sources against Discord after restarting or reconnecting. Editing or deleting a summarized message invalidates the summary.

Turning memory off or asking the bot to forget everything clears affected summaries in the server. The bot can rebuild them from other members' exchanges. Your erased messages, messages from while memory was off and direct bot replies to those messages are excluded from saved summaries. Visible messages can still appear in live context. On first rollout, older visible messages from members with memory enabled are eligible because earlier versions kept no record of past erasure dates.

## Attachments and retouching

When preparing an answer, the bot reads attachments on the opening post and recent messages kept in context. Reattach an older file if you need its contents again.

- Attach up to four images for the selected chat model. KnownSphere accepts PNG, JPEG, WebP and the first frame of a GIF. It automatically prepares smaller copies as needed to fit [OpenAI's vision limits](https://developers.openai.com/api/docs/guides/images-vision#image-input-requirements), including the 512 MB request limit. Other chat providers may have smaller limits.
- Documents have a separate 12 MiB budget. The bot includes up to two PDFs of 8 MiB each and four text files of 256 KiB each. It clips each text file to 8,000 characters. Newer attachments take priority. Other file types are named only.
- Attachment text is untrusted data. A memory request still has to be in the member's own typed text. File contents stay out of the memory router.

When image generation is enabled, attach a PNG, JPEG, or WebP photo and ask the bot to retouch it, or reply directly to the photo in the thread. If the photo belongs to another member, mention KnownSphere or use a wake name in your reply. Forum chat sends eligible images to the selected chat model as described above. Press **Retouch** to start the separate OpenAI analysis and Sunburst edit. KnownSphere attaches the retouched PNG to the confirmation reply.

You can send the original photo. [OpenAI requires each edit image to be under 50 MB](https://developers.openai.com/api/reference/python/resources/images/methods/edit). KnownSphere automatically converts larger photos and style references, preserving transparency and resizing without cropping when needed.

To match a reference style, attach the original first and the style reference second, or reply directly to the original and attach the style reference. Describe the changes you want, then check both filenames and press **Retouch**.

Once you confirm, KnownSphere saves the source photo, any style reference, and any finished retouch on the bot host for 24 hours for operator review. The downloaded photos can still be reviewed if the edit or upload fails. The ZIP contains only the finished retouch. See [Retouch audit](../CODEBASE.md#retouch-audit) for storage and cleanup details.

If the retouched PNG is too large to attach, KnownSphere posts a smaller preview. If you requested the retouch, press **Export ZIP** on the result within 24 hours for a private download of the original PNG. You can also reply directly to the result with `export zip` or `export to zip` to post the ZIP in the thread. Both options work when the bot saved the original but couldn't attach the preview.

If the ZIP arrives in numbered parts, download them all into one folder and open `retouched-photo.zip.001` with 7-Zip. If the bot says the original wasn't saved, request a new retouch.
