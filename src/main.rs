use chrono::Local;
use database::{Cached, Database, FollowUp, Quota, QuotaLimits, QuotaUsage};
use dotenvy::dotenv;
use log::{debug, info, warn};
use std::env;
use std::sync::Arc;
use std::time::Instant;
use teloxide::net::Download;
use teloxide::prelude::*;
use teloxide::types::{ChatAction, FileId, FileMeta, InputFile, Me, MessageKind, ParseMode};
use teloxide::utils::command::BotCommands;
use types::{BotCommand, TaskType, audio_file};
use utils::{SentVoice, reply, send_result, send_voice, set_reaction, start_typing_indicator};

mod database;
mod enhance;
mod fluid;
mod llm;
mod media;
mod transcribe;
mod types;
mod utils;

const RATE_LIMIT_PER_MINUTE: usize = 25;
const RATE_LIMIT_PER_HOUR: usize = 150;
const MAX_DURATION: u32 = 30;
const MAX_FILE_SIZE: u32 = 20;
const USER_RATE_LIMIT_REACTION: &str = "🙊";
// llama.cpp translations and summaries are slow and share the GPU with
// whisper.cpp, so they get their own, much lower limits.
const LLM_LIMITS: QuotaLimits = QuotaLimits {
    per_user_hour: 15,
    per_user_day: 50,
    global_hour: 100,
};
// Translating writes out the whole transcript at ~12 tokens/s, about 15 s per
// minute of audio; 10 minutes stays well inside the LLM timeout.
const MAX_TRANSLATE_DURATION: u32 = 10;
// RE-USE takes about 85 seconds of the shared GPU per minute of audio at
// 32 kHz, during which transcriptions take about twice as long, so /enhance is
// limited the most: 12 recordings of up to a minute an hour hold the GPU for
// about a quarter of the time.
const ENHANCE_LIMITS: QuotaLimits = QuotaLimits {
    per_user_hour: 5,
    per_user_day: 15,
    global_hour: 12,
};
const MAX_ENHANCE_DURATION: u32 = 1;
// Reacted when the bot as a whole has hit the LLM or /enhance limit.
const BUSY_REACTION: &str = "😴";
// Reacted instead of replying when whisper.cpp, llama.cpp or RE-USE can't
// produce a result.
const FAILED_REACTION: &str = "💔";

const START_TEXT: &str = "Welcome! Send a voice message or video note to transcribe it, then reply to the transcript with a question to ask about it. You can also use /help to see all available commands.";
// Sent in DMs when a reply to one of the bot's messages can't be answered: the
// conversation expired, the bot restarted, the recording had no speech, or the
// message was never about a transcript, like an enhanced recording.
const TOO_OLD_TEXT: &str = "I can't answer questions about this message. It may be too old, the recording may have had no speech, or it isn't a transcript, translation or summary. Reply to the recording with /summarize to start again.";
const DONATE_TEXT: &str = "<b>Support duck_transcriber_bot</b>\n\
    If you would like to help cover hosting costs, you can donate!\n\n\
    <b>Bitcoin</b>\n\
    <code>bc1qqvahwa3we2eymeku5489kpdk29pvddnn8yruzy</code>\n\n\
    <b>Bitcoin Lightning</b>\n\
    <code>duckyblender@strike.me</code>\n\n\
    <b>Ethereum</b> (or any ERC20 token)\n\
    <code>0xd399774D0a969FC2ddF7D0D0f4f165638541408c</code>\n\n\
    <b>Nano</b>\n\
    <code>nano_3ociqkh6taqqu7q7h99oiyuasnkugm7bss87r1r4eph7dym3tmp3cebtosc5</code>\n\n\
    <b>Monero</b>\n\
    <code>49afHkLvAEAXmdCqhWDCYvZiBD942ouwrhxbwto2HXzoGW877umX2aEFcVf8qzpawuFTBo28TK5Kg8sSzSQSXh7D7YoKEeK</code>\n\n\
    Thank you for your support! 🦆";

#[tokio::main]
async fn main() {
    dotenv().ok();
    setup_logging().expect("Failed to setup logging");

    info!("Starting duck_transcriber bot");

    let bot = Bot::new(env::var("TELEGRAM_BOT_TOKEN").expect("TELEGRAM_BOT_TOKEN not set!"));
    let db = Arc::new(Database::default());

    let res = bot.set_my_commands(BotCommand::bot_commands()).await;
    if let Err(e) = res {
        warn!("Failed to set commands: {e:?}");
    }

    let db_cleanup = db.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(3600));
        loop {
            interval.tick().await;
            db_cleanup.cleanup_expired();
        }
    });

    let handler = dptree::entry().branch(Update::filter_message().endpoint(handle_message));

    let mut dispatcher = Dispatcher::builder(bot, handler)
        .dependencies(dptree::deps![db])
        .enable_ctrlc_handler()
        .build();

    info!("Bot started successfully");
    dispatcher.dispatch().await;
}

/// `me` is the bot's own account, which the dispatcher fetches once at startup.
async fn handle_message(
    bot: Bot,
    me: Me,
    message: Message,
    db: Arc<Database>,
) -> ResponseResult<()> {
    let Some(user_id) = message.from.as_ref().map(|user| user.id) else {
        debug!("Received message without user info");
        return Ok(());
    };

    // A command can also be the caption of the audio it is about.
    let command = message
        .text()
        .or(message.caption())
        .and_then(|text| BotCommand::parse(text, me.username()).ok());
    if let Some(command) = command {
        handle_command(&bot, &message, command, &db, user_id).await;
        return Ok(());
    }

    // A text reply to one of the bot's messages is a question about the
    // recording behind it. Unknown commands and commands for other bots aren't.
    if let Some(question) = message
        .text()
        .filter(|text| is_question(text, message.chat.is_private(), me.username()))
        && let Some(replied) = message.reply_to_message()
        && replied.from.as_ref().is_some_and(|user| user.id == me.id)
    {
        handle_follow_up(&bot, &db, &message, replied, question, user_id).await;
        return Ok(());
    }

    // Voice messages and video notes are transcribed everywhere, videos and
    // audio files only in DMs.
    let auto =
        message.voice().is_some() || message.video_note().is_some() || message.chat.is_private();
    if auto && let Some(file) = audio_file(&message) {
        handle_audio(&bot, &db, file, &message, TaskType::Transcribe, user_id).await;
    }

    Ok(())
}

async fn handle_command(
    bot: &Bot,
    message: &Message,
    command: BotCommand,
    db: &Database,
    user_id: UserId,
) {
    let html = Some(ParseMode::Html);
    let (task, usage) = match command {
        BotCommand::Help => {
            reply(bot, message, &BotCommand::descriptions().to_string(), None).await;
            return;
        }
        BotCommand::Start => {
            reply(bot, message, START_TEXT, None).await;
            return;
        }
        BotCommand::Privacy => {
            reply(bot, message, &privacy_text(), html).await;
            return;
        }
        BotCommand::Limits => {
            reply(bot, message, &limits_text(), html).await;
            return;
        }
        BotCommand::Donate => {
            reply(bot, message, DONATE_TEXT, html).await;
            return;
        }
        BotCommand::Transcribe => (TaskType::Transcribe, "transcribe it"),
        BotCommand::Fluid => (TaskType::Fluid, "transcribe it with Fluid Speech Pro"),
        BotCommand::Translate => (TaskType::Translate, "translate it"),
        BotCommand::Summarize => (TaskType::Summarize, "summarize it"),
        BotCommand::Caveman => (TaskType::Caveman, "summarize it like a caveman"),
        BotCommand::Enhance => (TaskType::Enhance, "clean it up"),
    };

    // The audio is in the command's own message, with the command as its
    // caption, or in the message the command replies to.
    match std::iter::once(message)
        .chain(message.reply_to_message())
        .find_map(audio_file)
    {
        Some(file) => handle_audio(bot, db, file, message, task, user_id).await,
        None => {
            let help = format!("Reply to an audio message or video note to {usage}.");
            reply(bot, message, &help, None).await;
        }
    }
}

/// Answers `question`, a reply to the bot's message `replied`, from the
/// transcript of the recording that message is about, and continues from the
/// questions and answers that led to it.
async fn handle_follow_up(
    bot: &Bot,
    db: &Database,
    request: &Message,
    replied: &Message,
    question: &str,
    user_id: UserId,
) {
    let Some(follow_up) = db.get_follow_up(request.chat.id, replied.id) else {
        // In groups people reply to the bot's messages to talk to each other.
        // Service messages, like the one that opens a forum topic, aren't
        // messages anyone meant to reply to.
        let result = matches!(replied.kind, MessageKind::Common(_));
        if request.chat.is_private() && result {
            reply(bot, request, TOO_OLD_TEXT, None).await;
        }
        return;
    };
    info!("Received a follow-up question about message {}", replied.id);
    // Checked before the rate limit, like in handle_audio.
    let Some(typing) =
        start_typing_indicator(bot.clone(), request.chat.id, ChatAction::Typing).await
    else {
        return;
    };
    let question = question.trim();
    let result = run_follow_up(db, &follow_up, question, user_id).await;
    drop(typing);

    match result {
        // Each answer can be asked about in turn, continuing from it.
        Ok(answer) => {
            if let Some(sent) = reply(bot, request, &answer, None).await {
                let follow_up = follow_up.then(question.to_string(), answer);
                db.set_follow_up(sent.chat.id, sent.id, follow_up);
            }
        }
        Err(Stop::Reply(text)) => {
            reply(bot, request, &text, None).await;
        }
        Err(Stop::React(emoji)) => set_reaction(bot, request, emoji).await,
    }
}

/// The answer to a follow-up question. Questions count against the same limits
/// as summaries.
async fn run_follow_up(
    db: &Database,
    follow_up: &FollowUp,
    question: &str,
    user_id: UserId,
) -> Result<String, Stop> {
    if !db.check_and_record_usage(user_id, RATE_LIMIT_PER_MINUTE, RATE_LIMIT_PER_HOUR) {
        return Err(Stop::React(USER_RATE_LIMIT_REACTION));
    }
    check_quota(db, Quota::Llm, user_id, &LLM_LIMITS)?;

    info!("Asking {} a follow-up question", llm::LLM_MODEL);
    llm::ask(&follow_up.transcript, &follow_up.turns, question)
        .await
        .map_err(|e| {
            warn!("Failed to answer a follow-up question: {e}");
            Stop::React(FAILED_REACTION)
        })
}

fn privacy_text() -> String {
    format!(
        "<b>Privacy Policy:</b>\n\n\
        • Bot is open source: https://github.com/DuckyBlender/duck_transcriber\n\
        • All cache is in-memory only and cleared on bot restart\n\
        • Transcriptions/translations cache for 7 days; summaries for 1 hour\n\
        • Rate limits use temporary in-memory per-user timestamps\n\
        • Questions about a recording, their answers and its transcript are kept in memory for 24 hours, so you can keep asking\n\
        • Message contents and user details are not stored in logs\n\
        • Join @sussy_announcements for support/questions\n\
        • Transcribes with {} running locally on an RTX 3050 Mobile\n\
        • /fluid transcribes with {} running locally on the CPU\n\
        • Translates and summarizes with {} running locally on the same machine\n\
        • /enhance cleans up audio with {} running locally on the same GPU\n\
        • Audio and text are never sent to any third-party service",
        transcribe::WHISPER_MODEL,
        fluid::FLUID_MODEL,
        llm::LLM_MODEL,
        enhance::REUSE_MODEL
    )
}

fn limits_text() -> String {
    format!(
        "<b>📊 Rate Limit Info</b>\n\n\
        <b>All audio commands</b> (per user)\n\
        • <b>Per Minute:</b> {} requests\n\
        • <b>Per Hour:</b> {} requests\n\n\
        <b>/translate, /summarize, /caveman and follow-up questions</b>\n\
        • <b>Per User:</b> {} per hour, {} per day\n\
        • <b>Whole Bot:</b> {} per hour\n\
        • <b>/translate:</b> recordings up to {} minutes\n\n\
        <b>/enhance</b>\n\
        • <b>Per User:</b> {} per hour, {} per day\n\
        • <b>Whole Bot:</b> {} per hour\n\
        • Recordings up to {}\n\n\
        Results that are already cached don't count. Everything runs on one local GPU, so the AI commands are limited to keep the bot fast for everyone.\n\n\
        <b>Reactions</b>\n\
        • 🙊 You hit your limit\n\
        • 😴 The bot is busy, try again later\n\
        • 💔 Transcription or the AI failed, try again later",
        RATE_LIMIT_PER_MINUTE,
        RATE_LIMIT_PER_HOUR,
        LLM_LIMITS.per_user_hour,
        LLM_LIMITS.per_user_day,
        LLM_LIMITS.global_hour,
        MAX_TRANSLATE_DURATION,
        ENHANCE_LIMITS.per_user_hour,
        ENHANCE_LIMITS.per_user_day,
        ENHANCE_LIMITS.global_hour,
        minutes(MAX_ENHANCE_DURATION)
    )
}

/// Why an audio request ended without a result, and how the user hears about it.
enum Stop {
    /// Replies with this text: limits and download errors the user can act on.
    Reply(String),
    /// Reacts instead, so failures and limits stay quiet in groups.
    React(&'static str),
}

/// What an audio request is answered with: text, or for /enhance the cleaned
/// up recording as a voice message.
enum Answer {
    /// The result and the transcript it came from, which questions about the
    /// result are answered from. `None` when it couldn't be made.
    Text {
        text: String,
        transcript: Option<String>,
    },
    Voice {
        voice: InputFile,
        seconds: u32,
    },
}

/// Runs `task` on `file` and answers `request`. Every audio command and every
/// automatic transcription goes through here.
async fn handle_audio(
    bot: &Bot,
    db: &Database,
    file: &FileMeta,
    request: &Message,
    task: TaskType,
    user_id: UserId,
) {
    info!("Received audio {} for {task}", file.unique_id);
    let action = match task {
        TaskType::Enhance => ChatAction::UploadVoice,
        _ => ChatAction::Typing,
    };
    // Checked before the rate limit so a chat where the bot can't post doesn't
    // use up the sender's quota.
    let Some(typing) = start_typing_indicator(bot.clone(), request.chat.id, action).await else {
        return;
    };
    let result = match task {
        TaskType::Enhance => run_enhance(bot, db, file, user_id).await,
        _ => run_task(bot, db, file, task, user_id).await,
    };
    drop(typing);

    match result {
        Ok(Answer::Text { text, transcript }) => {
            let sent = send_result(bot, request, &text, task).await;
            // Recordings without speech have nothing to ask about.
            if let Some(sent) = sent
                && let Some(transcript) = transcript.filter(|text| !text.is_empty())
                && can_ask_about(task, request.chat.is_private())
            {
                let follow_up = FollowUp::new(transcript.into());
                db.set_follow_up(sent.chat.id, sent.id, follow_up);
            }
        }
        Ok(Answer::Voice { voice, seconds }) => {
            match send_voice(bot, request, voice, seconds).await {
                // Telegram sends a file it already has again by its id, so the
                // id is what gets cached.
                SentVoice::Voice(id) => {
                    let cached = Cached {
                        text: id.0,
                        seconds,
                    };
                    db.set_cached(&file.unique_id, task, cached);
                }
                SentVoice::Document => {}
                SentVoice::Failed => set_reaction(bot, request, FAILED_REACTION).await,
            }
        }
        Err(Stop::Reply(text)) => {
            reply(bot, request, &text, None).await;
        }
        Err(Stop::React(emoji)) => set_reaction(bot, request, emoji).await,
    }
}

/// Whether a text reply to the bot is meant as a question. In DMs every reply
/// is; in groups people also reply to the bot's messages to talk to each other,
/// so only replies that mention the bot or end in a question mark are.
fn is_question(text: &str, private: bool, username: &str) -> bool {
    if text.starts_with('/') {
        return false;
    }
    private
        || text.trim_end().ends_with(['?', '？'])
        || text
            .to_lowercase()
            .contains(&format!("@{}", username.to_lowercase()))
}

/// Whether a reply to the result of `task` is a question for the bot. In groups
/// people reply to transcripts to talk to each other, and an enhanced recording
/// has no text of its own.
fn can_ask_about(task: TaskType, private: bool) -> bool {
    match task {
        TaskType::Summarize | TaskType::Caveman | TaskType::Translate => true,
        TaskType::Transcribe | TaskType::Fluid => private,
        TaskType::Enhance => false,
    }
}

/// The result of `task`, from the cache when it can. Cached results cost no LLM
/// quota and skip the length limits, which they passed when they were made.
async fn run_task(
    bot: &Bot,
    db: &Database,
    file: &FileMeta,
    task: TaskType,
    user_id: UserId,
) -> Result<Answer, Stop> {
    if !db.check_and_record_usage(user_id, RATE_LIMIT_PER_MINUTE, RATE_LIMIT_PER_HOUR) {
        return Err(Stop::React(USER_RATE_LIMIT_REACTION));
    }

    let prompt = llm::prompt(task);
    // Transcripts are cached by get_transcript; llama.cpp results have their own
    // slots.
    if prompt.is_some()
        && let Some(cached) = db.get_cached(&file.unique_id, task)
    {
        info!(
            "Found the {task} result for {} in the cache",
            file.unique_id
        );
        // Questions about it are answered from the whisper.cpp transcript it
        // was made from. That can expire first, and is then transcribed again,
        // which costs no LLM quota.
        let transcript = get_transcript(bot, db, file, task).await.ok();
        return Ok(Answer::Text {
            text: cached.text,
            transcript: transcript.map(|transcript| transcript.text),
        });
    }

    let transcript = get_transcript(bot, db, file, task).await?;
    // Recordings without speech never reach llama.cpp, so they use no LLM quota.
    if transcript.text.is_empty() {
        return match task {
            TaskType::Summarize | TaskType::Caveman => {
                Err(Stop::Reply("No text found in audio".to_string()))
            }
            _ => Ok(Answer::Text {
                text: "<no text>".to_string(),
                transcript: None,
            }),
        };
    }
    let Some(prompt) = prompt else {
        return Ok(Answer::Text {
            text: transcript.text.clone(),
            transcript: Some(transcript.text),
        });
    };

    check_quota(db, Quota::Llm, user_id, &LLM_LIMITS)?;

    info!("Asking {} to {task}", llm::LLM_MODEL);
    // The model translates and summarizes straight from the original language.
    let text = llm::chat(prompt, &transcript.text).await.map_err(|e| {
        warn!("Failed to {task} the transcript: {e}");
        Stop::React(FAILED_REACTION)
    })?;

    let result = Cached {
        text,
        seconds: transcript.seconds,
    };
    db.set_cached(&file.unique_id, task, result.clone());
    Ok(Answer::Text {
        text: result.text,
        transcript: Some(transcript.text),
    })
}

/// The cleaned up recording for /enhance: sent again from the cache when it
/// can, or downloaded, decoded and run through RE-USE now.
async fn run_enhance(
    bot: &Bot,
    db: &Database,
    file: &FileMeta,
    user_id: UserId,
) -> Result<Answer, Stop> {
    if !db.check_and_record_usage(user_id, RATE_LIMIT_PER_MINUTE, RATE_LIMIT_PER_HOUR) {
        return Err(Stop::React(USER_RATE_LIMIT_REACTION));
    }
    // Cached results cost no quota and skip the length limit, which they passed
    // when they were made.
    if let Some(cached) = db.get_cached(&file.unique_id, TaskType::Enhance) {
        info!("Found the enhanced {} in the cache", file.unique_id);
        return Ok(Answer::Voice {
            voice: InputFile::file_id(FileId(cached.text)),
            seconds: cached.seconds,
        });
    }

    let audio = download(bot, file).await?;
    let wav = media::to_wav(audio, enhance::SAMPLE_RATE, max_seconds(TaskType::Enhance))
        .await
        .ok_or(Stop::React(FAILED_REACTION))?;
    check_length(TaskType::Enhance, wav.seconds).map_err(Stop::Reply)?;
    let slot = enhance::queue().ok_or(Stop::React(BUSY_REACTION))?;
    // Counted only now, so recordings that are too long, broken or turned away
    // cost nothing.
    check_quota(db, Quota::Enhance, user_id, &ENHANCE_LIMITS)?;

    info!(
        "Enhancing {}s of audio with {}",
        wav.seconds,
        enhance::REUSE_MODEL
    );
    let started = Instant::now();
    let enhanced = enhance::enhance(&slot, wav.bytes).await.map_err(|e| {
        warn!("Failed to enhance audio: {e}");
        Stop::React(FAILED_REACTION)
    })?;
    let voice = media::to_voice(enhanced)
        .await
        .ok_or(Stop::React(FAILED_REACTION))?;
    info!("Enhanced audio in {}ms", started.elapsed().as_millis());

    Ok(Answer::Voice {
        voice: InputFile::memory(voice).file_name("enhanced.ogg"),
        seconds: wav.seconds,
    })
}

/// Records one use of `quota` for the user, or says how to react when the user
/// or the whole bot is over its limits.
fn check_quota(
    db: &Database,
    quota: Quota,
    user_id: UserId,
    limits: &QuotaLimits,
) -> Result<(), Stop> {
    match db.check_and_record_quota(quota, user_id, limits) {
        QuotaUsage::Allowed => Ok(()),
        QuotaUsage::UserLimited => Err(Stop::React(USER_RATE_LIMIT_REACTION)),
        QuotaUsage::GlobalLimited => Err(Stop::React(BUSY_REACTION)),
    }
}

/// The transcript `task` starts from, with the decoded length of its
/// recording: from the cache, or downloaded, decoded and transcribed now.
/// Recordings too long for `task` are refused before anything is transcribed.
async fn get_transcript(
    bot: &Bot,
    db: &Database,
    file: &FileMeta,
    task: TaskType,
) -> Result<Cached, Stop> {
    // Only /fluid uses Fluid; translations and summaries start from the
    // whisper.cpp transcript, so they reuse what /transcribe cached.
    let source = match task {
        TaskType::Fluid => TaskType::Fluid,
        _ => TaskType::Transcribe,
    };
    if let Some(cached) = db.get_cached(&file.unique_id, source) {
        info!("Found the transcript of {} in the cache", file.unique_id);
        // Its length was measured when it was transcribed, so /translate's
        // limit holds without downloading the recording again.
        check_length(task, cached.seconds).map_err(Stop::Reply)?;
        return Ok(cached);
    }

    let audio = download(bot, file).await?;
    let wav = media::to_wav(audio, media::SPEECH_RATE, max_seconds(task))
        .await
        .ok_or(Stop::React(FAILED_REACTION))?;
    check_length(task, wav.seconds).map_err(Stop::Reply)?;

    let engine = match source {
        TaskType::Fluid => fluid::FLUID_MODEL,
        _ => transcribe::WHISPER_MODEL,
    };
    info!("Transcribing {}s of audio with {engine}", wav.seconds);
    let started = Instant::now();
    let text = match source {
        TaskType::Fluid => fluid::transcribe(wav.bytes).await,
        _ => transcribe::transcribe(wav.bytes).await,
    }
    .map_err(|e| {
        warn!("Failed to transcribe audio: {e}");
        Stop::React(FAILED_REACTION)
    })?;
    info!("Transcribed audio in {}ms", started.elapsed().as_millis());

    let transcript = Cached {
        text: text.trim().to_string(),
        seconds: wav.seconds,
    };
    db.set_cached(&file.unique_id, source, transcript.clone());
    Ok(transcript)
}

/// Downloads the file. Its size, unlike its length, comes from Telegram's
/// servers, and the Bot API can't download bigger files anyway; the check just
/// tells the user why.
async fn download(bot: &Bot, file: &FileMeta) -> Result<Vec<u8>, Stop> {
    if file.size > MAX_FILE_SIZE * 1024 * 1024 {
        warn!("File is larger than {MAX_FILE_SIZE}MB");
        return Err(Stop::Reply(format!(
            "File can't be larger than {MAX_FILE_SIZE}MB (is {:.2}MB)",
            file.size as f64 / 1024.0 / 1024.0
        )));
    }

    let failed = |e: String| {
        warn!("Failed to download audio: {e}");
        Stop::Reply(format!("Error: {e}"))
    };
    let path = bot
        .get_file(file.id.clone())
        .await
        .map_err(|e| failed(format!("Failed to get file: {e}")))?
        .path;
    let mut audio = Vec::new();
    bot.download_file(&path, &mut audio)
        .await
        .map_err(|e| failed(format!("Failed to download file: {e}")))?;
    Ok(audio)
}

/// The longest recording `task` accepts, in seconds.
fn max_seconds(task: TaskType) -> u32 {
    60 * match task {
        TaskType::Translate => MAX_TRANSLATE_DURATION,
        TaskType::Enhance => MAX_ENHANCE_DURATION,
        _ => MAX_DURATION,
    }
}

/// Refuses recordings longer than `task` accepts. `seconds` is always the
/// decoded length, never the one Telegram reports.
fn check_length(task: TaskType, seconds: u32) -> Result<(), String> {
    if seconds <= max_seconds(task) {
        return Ok(());
    }
    warn!("Refusing {seconds}s of audio for {task}");
    Err(match task {
        TaskType::Translate => {
            format!("Translation is limited to recordings up to {MAX_TRANSLATE_DURATION} minutes.")
        }
        TaskType::Enhance => {
            format!(
                "/enhance is limited to recordings up to {}.",
                minutes(MAX_ENHANCE_DURATION)
            )
        }
        _ => format!("Duration is above {MAX_DURATION} minutes"),
    })
}

/// "1 minute", "2 minutes".
fn minutes(n: u32) -> String {
    format!("{n} minute{}", if n == 1 { "" } else { "s" })
}

fn setup_logging() -> Result<(), fern::InitError> {
    let log_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("bot.log")?;

    fern::Dispatch::new()
        .format(|out, message, record| {
            out.finish(format_args!(
                "[{}][{}] {}",
                Local::now().format("%Y-%m-%d %H:%M:%S"),
                record.level(),
                message
            ))
        })
        .level(log::LevelFilter::Info)
        .chain(std::io::stdout())
        .chain(log_file)
        .apply()?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translate_has_its_own_length_limit() {
        let translate_limit = "Translation is limited to recordings up to 10 minutes.";
        assert!(check_length(TaskType::Translate, 600).is_ok());
        assert_eq!(
            check_length(TaskType::Translate, 601).unwrap_err(),
            translate_limit
        );
        assert_eq!(
            check_length(TaskType::Translate, 3600).unwrap_err(),
            translate_limit
        );
        assert!(check_length(TaskType::Summarize, 1800).is_ok());
        assert_eq!(
            check_length(TaskType::Fluid, 1801).unwrap_err(),
            "Duration is above 30 minutes"
        );
    }

    #[test]
    fn replies_to_transcripts_are_questions_only_in_dms() {
        for task in [TaskType::Summarize, TaskType::Caveman, TaskType::Translate] {
            assert!(can_ask_about(task, true));
            assert!(can_ask_about(task, false));
        }
        for task in [TaskType::Transcribe, TaskType::Fluid] {
            assert!(can_ask_about(task, true));
            assert!(!can_ask_about(task, false));
        }
        assert!(!can_ask_about(TaskType::Enhance, true));
        assert!(!can_ask_about(TaskType::Enhance, false));
    }

    #[test]
    fn enhance_has_its_own_length_limit() {
        assert!(check_length(TaskType::Enhance, 60).is_ok());
        assert_eq!(
            check_length(TaskType::Enhance, 61).unwrap_err(),
            "/enhance is limited to recordings up to 1 minute."
        );
    }

    #[test]
    fn groups_only_take_questions_and_mentions() {
        let bot = "duck_transcriber_bot";
        assert!(is_question("lol", true, bot));
        assert!(!is_question("lol", false, bot));
        assert!(is_question("who is that? ", false, bot));
        assert!(is_question("kto to？", false, bot));
        assert!(is_question(
            "@Duck_Transcriber_Bot summarize the plan",
            false,
            bot
        ));
        assert!(!is_question("/summarize", true, bot));
    }
}
