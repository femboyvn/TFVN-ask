use crate::{
    component_user_id, endpoints, ephemeral_notice, finish_send, load_channel_facts,
    modal_input_text, modal_user_id, model_lock, quiz, respond, schedule, split_discord_message,
    visible_reply, BotResult, ChatScope, Handler, State,
};
use serenity::all::{
    ButtonStyle, ChannelId, ComponentInteraction, ComponentInteractionDataKind, Context, GuildId,
    InputTextStyle, Message, ModalInteraction,
};
use serenity::builder::{
    CreateActionRow, CreateAllowedMentions, CreateButton, CreateInputText,
    CreateInteractionResponse, CreateInteractionResponseFollowup, CreateMessage, CreateModal,
    CreateSelectMenu, CreateSelectMenuKind, CreateSelectMenuOption, EditInteractionResponse,
};

pub const PREFIX: &str = "quiz-ui:";
pub const LAUNCH_TEXT: &str = "Your quiz is ready. Open it to answer in Discord.";
const MAX_SELECT_OPTIONS: usize = 25;
const MAX_OPTION_LABEL_CHARS: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Open,
    Question,
    Pick,
    PickMore,
    Write,
    Save,
    Options,
    Grade,
}

impl Action {
    fn id(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Question => "question",
            Self::Pick => "pick",
            Self::PickMore => "pick-more",
            Self::Write => "write",
            Self::Save => "save",
            Self::Options => "options",
            Self::Grade => "grade",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Control {
    user: u64,
    quiz: u64,
    number: usize,
    action: Action,
}

impl Control {
    fn id(self, action: Action, number: usize) -> String {
        let Self { user, quiz, .. } = self;
        let action = action.id();
        format!("{PREFIX}{user}:{quiz}:{number}:{action}")
    }

    fn parse(id: &str) -> Option<Self> {
        let mut parts = id.strip_prefix(PREFIX)?.split(':');
        let user = parts.next()?.parse().ok().filter(|id| *id > 0)?;
        let quiz = parts.next()?.parse().ok().filter(|id| *id > 0)?;
        let number = parts.next()?.parse().ok().filter(|n| *n > 0)?;
        let action = match parts.next()? {
            "open" => Action::Open,
            "question" => Action::Question,
            "pick" => Action::Pick,
            "pick-more" => Action::PickMore,
            "write" => Action::Write,
            "save" => Action::Save,
            "options" => Action::Options,
            "grade" => Action::Grade,
            _ => return None,
        };
        parts.next().is_none().then_some(Self {
            user,
            quiz,
            number,
            action,
        })
    }
}

pub fn launch_row(user: u64, quiz: u64) -> CreateActionRow {
    let control = Control {
        user,
        quiz,
        number: 1,
        action: Action::Open,
    };
    CreateActionRow::Buttons(vec![CreateButton::new(control.id(Action::Open, 1))
        .label("Open quiz")
        .style(ButtonStyle::Primary)])
}

pub async fn post_launcher(
    ctx: &Context,
    original: &Message,
    user: u64,
    quiz: u64,
    label: &str,
) -> BotResult<()> {
    finish_send(
        original.channel_id.send_message(
            &ctx.http,
            CreateMessage::new()
                .content(visible_reply(LAUNCH_TEXT, label, false, false))
                .reference_message(original)
                .allowed_mentions(CreateAllowedMentions::new().replied_user(false))
                .components(vec![launch_row(user, quiz)]),
        ),
    )
    .await?;
    Ok(())
}

struct Page {
    content: String,
    rows: Vec<CreateActionRow>,
}

impl Page {
    fn question(issued: &quiz::Answers, control: Control) -> Option<Self> {
        let number = control.number;
        let (question, options) = issued.question(number)?;
        let answer = issued.answer(number);
        let total = issued.total();
        let answered = issued.answered();
        let content =
            format!("**Question {number} of {total}** · {answered} answered\n\n{question}");
        let mut rows = Vec::new();
        let mut navigation = Vec::new();
        if number > 1 {
            navigation.push(
                CreateButton::new(control.id(Action::Question, number - 1)).label("Previous"),
            );
        }
        if number < total {
            navigation
                .push(CreateButton::new(control.id(Action::Question, number + 1)).label("Next"));
        }
        if options.is_empty() {
            navigation.push(
                CreateButton::new(control.id(Action::Write, number))
                    .label(if answer.is_some() {
                        "Edit answer"
                    } else {
                        "Write answer"
                    })
                    .style(ButtonStyle::Primary),
            );
        } else {
            let items = ('A'..='Z')
                .zip(options)
                .map(|(letter, option)| {
                    let letter = letter.to_string();
                    CreateSelectMenuOption::new(option_label(&letter, option), &letter)
                        .default_selection(
                            answer.is_some_and(|answer| answer.eq_ignore_ascii_case(&letter)),
                        )
                })
                .collect::<Vec<_>>();
            for (index, items) in items.chunks(MAX_SELECT_OPTIONS).enumerate() {
                let action = if index == 0 {
                    Action::Pick
                } else {
                    Action::PickMore
                };
                rows.push(CreateActionRow::SelectMenu(
                    CreateSelectMenu::new(
                        control.id(action, number),
                        CreateSelectMenuKind::String {
                            options: items.to_vec(),
                        },
                    )
                    .placeholder(if index == 0 {
                        "Choose an answer"
                    } else {
                        "Additional choices"
                    })
                    .min_values(1)
                    .max_values(1),
                ));
            }
            if options
                .iter()
                .any(|option| option.chars().count() > MAX_OPTION_LABEL_CHARS - 3)
            {
                navigation.push(
                    CreateButton::new(control.id(Action::Options, number))
                        .label("Read full choices"),
                );
            }
        }
        navigation.push(
            CreateButton::new(control.id(Action::Grade, number))
                .label(if answered < total {
                    "Grade answered"
                } else {
                    "Grade quiz"
                })
                .style(ButtonStyle::Success)
                .disabled(answered == 0),
        );
        rows.push(CreateActionRow::Buttons(navigation));
        Some(Self { content, rows })
    }

    fn edit(self) -> EditInteractionResponse {
        EditInteractionResponse::new()
            .content(self.content)
            .components(self.rows)
            .allowed_mentions(CreateAllowedMentions::new())
    }
}

fn option_label(letter: &str, text: &str) -> String {
    let limit = MAX_OPTION_LABEL_CHARS - 3;
    if text.chars().count() <= limit {
        return format!("{letter}. {text}");
    }
    let clipped: String = text.chars().take(limit - 1).collect();
    format!("{letter}. {clipped}…")
}

fn full_options(issued: &quiz::Answers, number: usize) -> Option<String> {
    let (_, options) = issued.question(number)?;
    (!options.is_empty()).then(|| {
        ('A'..='Z')
            .zip(options)
            .map(|(letter, option)| format!("{letter}. {option}"))
            .collect::<Vec<_>>()
            .join("\n")
    })
}

fn answer_modal(issued: &quiz::Answers, control: Control) -> Option<CreateModal> {
    let (_, options) = issued.question(control.number)?;
    if !options.is_empty() {
        return None;
    }
    let mut input = CreateInputText::new(InputTextStyle::Paragraph, "Your answer", "answer")
        .min_length(1)
        .max_length(quiz::MAX_ANSWER_CHARS)
        .required(true);
    if let Some(answer) = issued.answer(control.number) {
        input = input.value(answer);
    }
    Some(
        CreateModal::new(
            control.id(Action::Save, control.number),
            format!("Answer question {}", control.number),
        )
        .components(vec![CreateActionRow::InputText(input)]),
    )
}

enum Interaction<'a> {
    Component(&'a ComponentInteraction),
    Form(&'a ModalInteraction),
}

impl Interaction<'_> {
    async fn edit(&self, ctx: &Context, page: Page) -> BotResult<()> {
        match self {
            Self::Component(event) => event.edit_response(&ctx.http, page.edit()).await?,
            Self::Form(event) => event.edit_response(&ctx.http, page.edit()).await?,
        };
        Ok(())
    }

    async fn followup(&self, ctx: &Context, text: &str) -> BotResult<()> {
        let message = CreateInteractionResponseFollowup::new()
            .content(text)
            .ephemeral(true)
            .allowed_mentions(CreateAllowedMentions::new());
        match self {
            Self::Component(event) => event.create_followup(&ctx.http, message).await?,
            Self::Form(event) => event.create_followup(&ctx.http, message).await?,
        };
        Ok(())
    }

    async fn text(&self, ctx: &Context, text: &str) -> BotResult<()> {
        let mut chunks = split_discord_message(text).into_iter();
        if let Some(content) = chunks.next() {
            self.edit(
                ctx,
                Page {
                    content,
                    rows: vec![],
                },
            )
            .await?;
        }
        for chunk in chunks {
            self.followup(ctx, &chunk).await?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct Owner {
    guild: GuildId,
    channel: ChannelId,
    user: u64,
}

impl Owner {
    async fn load(self, state: &State, interaction: u64) -> Result<quiz::Context, String> {
        state
            .load_quiz(self.guild.get(), self.user, self.channel.get(), interaction)
            .await
    }
}

enum Update {
    Question(Page),
    Grade(quiz::Reply),
}

impl Handler {
    pub(super) async fn handle_quiz_control(
        &self,
        ctx: &Context,
        event: &ComponentInteraction,
    ) -> BotResult<()> {
        let Some(control) = Control::parse(&event.data.custom_id) else {
            return Ok(());
        };
        let Some(guild) = event.guild_id else {
            return Ok(());
        };
        if control.user != component_user_id(event) || !self.is_quiz_message(&event.message) {
            return respond(
                ctx,
                event,
                ephemeral_notice("Only the quiz owner can use these controls."),
            )
            .await;
        }
        let owner = Owner {
            guild,
            channel: event.channel_id,
            user: control.user,
        };
        let interaction = Interaction::Component(event);
        let id = event.id.get();
        let choice = match (&event.data.kind, control.action) {
            (
                ComponentInteractionDataKind::StringSelect { values },
                Action::Pick | Action::PickMore,
            ) => {
                let [value] = values.as_slice() else {
                    return respond(ctx, event, ephemeral_notice("Choose one answer.")).await;
                };
                let Some(letter) = value
                    .chars()
                    .next()
                    .filter(|letter| value.len() == 1 && letter.is_ascii_uppercase())
                else {
                    return respond(
                        ctx,
                        event,
                        ephemeral_notice("Choose an answer from the menu."),
                    )
                    .await;
                };
                Some(quiz::UiAnswer::Choice(letter))
            }
            (
                ComponentInteractionDataKind::Button,
                Action::Save | Action::Pick | Action::PickMore,
            ) => return Ok(()),
            (ComponentInteractionDataKind::Button, _) => None,
            _ => return Ok(()),
        };
        if control.action == Action::Write {
            let result = owner.load(&self.state, id).await;
            let modal = result
                .as_ref()
                .ok()
                .and_then(|context| context.issued_quiz(control.quiz))
                .and_then(|issued| answer_modal(issued, control));
            if let Some(modal) = modal {
                return respond(ctx, event, CreateInteractionResponse::Modal(modal)).await;
            }
            return respond(
                ctx,
                event,
                ephemeral_notice("This question is unavailable. Reopen the quiz to keep going."),
            )
            .await;
        }

        if matches!(control.action, Action::Open | Action::Options) {
            event.defer_ephemeral(&ctx.http).await?;
        } else {
            event.defer(&ctx.http).await?;
        }
        if choice.is_some() || control.action == Action::Grade {
            let result = self
                .update_quiz_from_ui(ctx, &event.message, owner, control, id, choice)
                .await;
            return send_update(ctx, &interaction, result).await;
        }
        let lookup = if control.action == Action::Open {
            control.quiz
        } else {
            id
        };
        let result = owner.load(&self.state, lookup).await;
        if let Ok(quiz::Context {
            grade: Some(grade), ..
        }) = &result
        {
            return interaction
                .text(ctx, &visible_reply(&grade.text, &grade.label, false, false))
                .await;
        }
        let issued = match &result {
            Ok(context) => context.issued_quiz(control.quiz),
            Err(error) => {
                eprintln!("Could not load the quiz interface: {error}");
                None
            }
        };
        if let Some(issued) = issued {
            if control.action == Action::Options {
                if let Some(text) = full_options(issued, control.number) {
                    return interaction.text(ctx, &text).await;
                }
            } else {
                let number = if control.action == Action::Open {
                    issued.next_unanswered(0).unwrap_or(1)
                } else {
                    control.number
                };
                if let Some(page) = Page::question(issued, Control { number, ..control }) {
                    return interaction.edit(ctx, page).await;
                }
            }
        }
        if matches!(control.action, Action::Open | Action::Options) {
            interaction
                .text(ctx, "This quiz is no longer available.")
                .await
        } else {
            interaction
                .followup(ctx, "This quiz is no longer available.")
                .await
        }
    }

    pub(super) async fn handle_quiz_form(
        &self,
        ctx: &Context,
        event: &ModalInteraction,
    ) -> BotResult<()> {
        let Some(control) =
            Control::parse(&event.data.custom_id).filter(|control| control.action == Action::Save)
        else {
            return Ok(());
        };
        let (Some(guild), Some(message), Some(answer)) =
            (event.guild_id, &event.message, modal_input_text(event))
        else {
            event
                .create_response(
                    &ctx.http,
                    ephemeral_notice("Reopen the quiz to enter an answer."),
                )
                .await?;
            return Ok(());
        };
        if control.user != modal_user_id(event) || !self.is_quiz_message(message) {
            event
                .create_response(
                    &ctx.http,
                    ephemeral_notice("Only the quiz owner can answer."),
                )
                .await?;
            return Ok(());
        }
        event
            .create_response(&ctx.http, CreateInteractionResponse::Acknowledge)
            .await?;
        let owner = Owner {
            guild,
            channel: event.channel_id,
            user: control.user,
        };
        let result = self
            .update_quiz_from_ui(
                ctx,
                message,
                owner,
                control,
                event.id.get(),
                Some(quiz::UiAnswer::Text(answer)),
            )
            .await;
        send_update(ctx, &Interaction::Form(event), result).await
    }

    fn is_quiz_message(&self, message: &Message) -> bool {
        let bot = self.state.bot_id.load(std::sync::atomic::Ordering::Relaxed);
        bot != 0 && message.author.id.get() == bot
    }

    async fn update_quiz_from_ui(
        &self,
        ctx: &Context,
        message: &Message,
        owner: Owner,
        control: Control,
        interaction: u64,
        answer: Option<quiz::UiAnswer<'_>>,
    ) -> Result<Update, String> {
        let channel = owner.channel.get();
        let guild = owner.guild.get();
        let user = owner.user;
        let forum = self.is_new_forum_thread(ctx, message).await;
        let _thread_guard = if forum {
            Some(
                self.state
                    .lock_for(&format!("forum:{channel}"))
                    .await
                    .lock_owned()
                    .await,
            )
        } else {
            None
        };
        let lock = self.state.lock_for(&format!("{guild}:{user}")).await;
        let _member_guard = lock.lock().await;
        let context = owner
            .load(&self.state, interaction)
            .await
            .map_err(|error| {
                eprintln!("Could not load the quiz answer: {error}");
                "I couldn't open your quiz just now.".to_owned()
            })?;
        let Some(issued) = context.issued_quiz(control.quiz) else {
            return context
                .reply
                .map(Update::Grade)
                .ok_or_else(|| "This quiz is no longer available.".into());
        };
        if context.reply.is_some() {
            return Page::question(issued, control)
                .map(Update::Question)
                .ok_or_else(|| "This question is unavailable.".into());
        }
        let grading_requested = answer.is_none();
        let submission = match answer {
            Some(answer) => issued.ui_submission(control.number, answer)?,
            None => issued.existing_submission(),
        };
        if !submission.has_answers() {
            return Err("Answer at least one question before grading.".into());
        }
        let turn = quiz::Turn::new(interaction, context, "");
        let scope = ChatScope {
            quiz: Some(&turn),
            questions: &[],
            guild,
            user,
            channel,
            phase: None,
            schedule_mode: schedule::Mode::Disabled,
            allow_image: false,
            retouch_attachments: Default::default(),
        };
        let key = if forum {
            model_lock::forum_key(channel)
        } else {
            model_lock::guild_key(guild, channel, user)
        };
        let model = self.state.chat_model_for(&key);
        if grading_requested || submission.complete() {
            let facts = load_channel_facts(ctx.http.as_ref(), owner.channel, guild).await;
            let attempts = self.state.attempts_for(Some(&model));
            let (change, label) = endpoints::retry_in_order(attempts, |attempt| {
                let facts = &facts;
                let submission = &submission;
                async move { self.state.grade_quiz(&attempt, facts, submission).await }
            })
            .await
            .map_err(|error| {
                eprintln!("Could not grade the quiz interface: {error}");
                "I couldn't grade the quiz just now. Please try again.".to_owned()
            })?;
            let reply = self
                .state
                .commit_quiz(scope, &turn, change, label)
                .await
                .map_err(save_error)?;
            if let Err(error) = self.state.model_locks.remember(&key, &reply.label) {
                eprintln!("Could not save the quiz model: {error}");
            }
            return Ok(Update::Grade(reply));
        }
        let number = submission
            .issued
            .next_unanswered(control.number)
            .unwrap_or(control.number);
        let page = Page::question(&submission.issued, Control { number, ..control })
            .ok_or("This question is unavailable.")?;
        self.state
            .commit_quiz(scope, &turn, submission.keep(), model)
            .await
            .map_err(save_error)?;
        Ok(Update::Question(page))
    }
}

fn save_error(error: String) -> String {
    eprintln!("Could not save a quiz interface response: {error}");
    "I couldn't save the quiz turn. Please try again.".into()
}

async fn send_update(
    ctx: &Context,
    interaction: &Interaction<'_>,
    result: Result<Update, String>,
) -> BotResult<()> {
    match result {
        Ok(Update::Question(page)) => interaction.edit(ctx, page).await,
        Ok(Update::Grade(grade)) => {
            interaction
                .text(ctx, &visible_reply(&grade.text, &grade.label, false, false))
                .await
        }
        Err(error) => interaction.followup(ctx, &error).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashSet;

    #[test]
    fn quiz_pages_show_native_answer_controls_without_private_rubrics() {
        let options = (0..26)
            .map(|index| format!("Option {index} {}", "界".repeat(110)))
            .collect::<Vec<_>>();
        let action = quiz::parse_action(
            &json!({
                "action":"issue",
                "instructions":"Send numbered answers.",
                "questions":[
                    {"prompt":"Choose the right option.", "options":options, "rubric":"Private key Z"},
                    {"prompt":"Explain your choice.", "rubric":"Private explanation"}
                ]
            }).to_string(),
        ).unwrap();
        let issued = quiz::Turn::new(42, quiz::Context::default(), "Make it a quiz")
            .setup(action)
            .unwrap();
        let context = quiz::Context {
            active: issued.active,
            ..Default::default()
        };
        let quiz = context.issued_quiz(42).unwrap();
        let launch = serde_json::to_value(launch_row(77, 42)).unwrap();
        let id = launch["components"][0]["custom_id"].as_str().unwrap();
        let control = Control::parse(id).unwrap();
        assert_eq!(control.user, 77);
        assert_eq!(control.quiz, 42);
        assert_eq!(control.action, Action::Open);
        let page = Page::question(quiz, control).unwrap();
        assert!(page.content.contains("Choose the right option."));
        let rows = serde_json::to_value(page.rows).unwrap();
        let choices = rows[0]["components"][0]["options"].as_array().unwrap();
        assert_eq!(choices.len(), 25);
        assert_eq!(choices[0]["label"].as_str().unwrap().chars().count(), 100);
        assert_eq!(rows[1]["components"][0]["options"][0]["value"], "Z");
        assert!(!rows.to_string().contains("Private"));
        assert!(full_options(quiz, 1).unwrap().contains(&"界".repeat(110)));
        assert!(answer_modal(quiz, control).is_none());

        let submission = quiz.ui_submission(1, quiz::UiAnswer::Choice('Z')).unwrap();
        let form_control = Control {
            number: 2,
            ..control
        };
        assert_eq!(submission.issued.next_unanswered(1), Some(2));
        assert!(submission
            .issued
            .ui_submission(2, quiz::UiAnswer::Choice('A'))
            .is_err());
        let form =
            serde_json::to_value(answer_modal(&submission.issued, form_control).unwrap()).unwrap();
        assert_eq!(form["components"][0]["components"][0]["type"], 4);
        assert_eq!(
            Control::parse(form["custom_id"].as_str().unwrap())
                .unwrap()
                .action,
            Action::Save
        );
        let complete = submission
            .issued
            .ui_submission(2, quiz::UiAnswer::Text("My answer\nwith two lines."))
            .unwrap();
        assert!(complete.complete());
        let revised = complete
            .issued
            .ui_submission(1, quiz::UiAnswer::Choice('A'))
            .unwrap();
        let page = Page::question(&revised.issued, control).unwrap();
        let rows = serde_json::to_value(page.rows).unwrap();
        assert_eq!(rows[0]["components"][0]["options"][0]["default"], true);
        let data = revised.grading_data();
        assert_eq!(data["answers"]["1"], "A");
        assert_eq!(data["answers"]["2"], "My answer\nwith two lines.");

        let ids = rows
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|row| row["components"].as_array().unwrap())
            .map(|component| component["custom_id"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(ids.len(), ids.iter().copied().collect::<HashSet<_>>().len());
    }
}
