use crate::types::TaskType;
use crate::utils::post_json;
use log::error;
use serde::{Deserialize, Serialize};
use std::env;
use std::time::Duration;

pub const LLM_MODEL: &str = "Nemotron 3.5 Bolt E4B";
const DEFAULT_LLM_URL: &str = "http://host.docker.internal:8081/v1/chat/completions";
// Translating a 10 minute recording takes about two and a half minutes on the
// shared laptop GPU.
const LLM_TIMEOUT: Duration = Duration::from_secs(300);

const TRANSLATE_PROMPT: &str = "You translate transcriptions of voice messages into English. Output only the English translation, keeping the speaker's meaning, tone and first-person voice. Do not add notes, quotes or explanations. If the text is already English, output it unchanged.";
const SUMMARY_PROMPT: &str = "You are an AI that explains transcriptions of voice messages. Don't speak as the user, instead describe what the user is saying. Always provide the summary in English, ensuring it is concise yet comprehensive. If the content is unclear, nonsensical, or you're unsure about the message's meaning, respond **only** with three question marks (`???`). Do not include any additional text, explanations, or formatting—output **strictly** the summary or `???`.";
const CAVEMAN_PROMPT: &str = "You are an AI that explains transcriptions of voice messages like a caveman. Don't speak as the user, instead describe what the user is saying in caveman language, always in English. Use all caps, no verbs. If the content is unclear, nonsensical, or you're unsure about the message's meaning, respond **only** with three question marks (`???`). Do not include any additional text, explanations, or formatting—output **strictly** the summary or `???`.";
const ASK_PROMPT: &str = "You answer questions about a voice message using its transcript. Answer in the language of the question. Be concise: a few sentences at most. If the transcript doesn't contain the answer, say so plainly instead of guessing. Don't speak as the speaker; describe what they said.";

/// What llama.cpp is asked to do with a transcript.
pub struct Prompt {
    system: &'static str,
    temperature: f32,
    max_tokens: u32,
}

/// The prompt for `task`, or `None` when the transcript itself is the result.
pub fn prompt(task: TaskType) -> Option<Prompt> {
    let (system, temperature, max_tokens) = match task {
        TaskType::Transcribe | TaskType::Fluid | TaskType::Enhance => return None,
        TaskType::Translate => (TRANSLATE_PROMPT, 0.2, 8192),
        TaskType::Summarize => (SUMMARY_PROMPT, 0.4, 512),
        TaskType::Caveman => (CAVEMAN_PROMPT, 0.7, 512),
    };
    Some(Prompt {
        system,
        temperature,
        max_tokens,
    })
}

/// Runs `prompt` on the transcript with the local llama.cpp server.
pub async fn chat(prompt: Prompt, transcript: &str) -> Result<String, String> {
    let messages = vec![
        message("system", prompt.system),
        message("user", transcript),
    ];
    complete(messages, prompt.temperature, prompt.max_tokens).await
}

/// Answers a question about a voice message from its transcript, continuing
/// from the earlier questions and answers in `turns`.
pub async fn ask(
    transcript: &str,
    turns: &[(String, String)],
    question: &str,
) -> Result<String, String> {
    complete(ask_messages(transcript, turns, question), 0.3, 512).await
}

/// The conversation `ask` sends: the transcript first, then each earlier
/// question and its answer, then the new question.
fn ask_messages(transcript: &str, turns: &[(String, String)], question: &str) -> Vec<ChatMessage> {
    // The transcript goes in the system message so user and assistant turns
    // alternate, which some chat templates require.
    let mut messages = vec![message(
        "system",
        &format!("{ASK_PROMPT}\n\nTranscript of the voice message:\n{transcript}"),
    )];
    for (asked, answered) in turns {
        messages.push(message("user", asked));
        messages.push(message("assistant", answered));
    }
    messages.push(message("user", question));
    messages
}

fn message(role: &str, content: &str) -> ChatMessage {
    ChatMessage {
        role: role.to_string(),
        content: content.to_string(),
    }
}

/// Sends `messages` to the local llama.cpp server and returns its answer.
async fn complete(
    messages: Vec<ChatMessage>,
    temperature: f32,
    max_tokens: u32,
) -> Result<String, String> {
    let url = env::var("LLM_URL").unwrap_or_else(|_| DEFAULT_LLM_URL.to_string());
    let request = ChatRequest {
        messages,
        temperature,
        top_p: 0.95,
        max_tokens,
        chat_template_kwargs: ChatTemplateKwargs {
            enable_thinking: false,
        },
    };

    let res: ChatResponse = post_json(
        "llama.cpp",
        reqwest::Client::new()
            .post(url)
            .timeout(LLM_TIMEOUT)
            .json(&request),
    )
    .await?;

    let content = res
        .choices
        .into_iter()
        .next()
        .map(|choice| choice.message.content.trim().to_string())
        .unwrap_or_default();

    if content.is_empty() {
        error!("llama.cpp returned an empty answer");
        return Err("llama.cpp returned an empty answer".to_string());
    }

    Ok(content)
}

#[derive(Serialize)]
struct ChatRequest {
    messages: Vec<ChatMessage>,
    temperature: f32,
    top_p: f32,
    max_tokens: u32,
    chat_template_kwargs: ChatTemplateKwargs,
}

#[derive(Serialize)]
struct ChatTemplateKwargs {
    enable_thinking: bool,
}

#[derive(Serialize, Deserialize)]
struct ChatMessage {
    role: String,
    #[serde(default)]
    content: String,
}

#[derive(Deserialize)]
struct ChatResponse {
    choices: Vec<ChatChoice>,
}

#[derive(Deserialize)]
struct ChatChoice {
    message: ChatMessage,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asks_with_the_transcript_then_earlier_turns_then_the_question() {
        let turns = [("Who?".to_string(), "Anna.".to_string())];
        let messages = ask_messages("Hi, it's Anna.", &turns, "Where?");
        let sent: Vec<(&str, &str)> = messages
            .iter()
            .map(|m| (m.role.as_str(), m.content.as_str()))
            .collect();
        let system = format!("{ASK_PROMPT}\n\nTranscript of the voice message:\nHi, it's Anna.");
        assert_eq!(
            sent,
            [
                ("system", system.as_str()),
                ("user", "Who?"),
                ("assistant", "Anna."),
                ("user", "Where?"),
            ]
        );
    }
}
