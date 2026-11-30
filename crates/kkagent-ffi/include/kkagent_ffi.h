/*
 * kkagent C ABI.
 *
 * Embeds the kkagent agent loop in a non-Rust program. The host supplies the
 * tools and the model configuration; the library runs the loop, manages the
 * context window and drives compaction.
 *
 * Threading: a `kk_agent` may be shared between threads. A single
 * `kk_conversation` runs one turn at a time; `kk_conversation_send` blocks the
 * calling thread until the turn finishes, and `kk_conversation_interrupt` may
 * be called from another thread meanwhile.
 *
 * While a turn runs, only `kk_conversation_interrupt` and the question calls
 * are available (from any thread, and from inside the event callback). Calls
 * that read the conversation - usage, messages, context_usage, set_model,
 * compact - never wait for the turn: they return NULL / KK_ERR_BUSY at once,
 * with the reason in `kk_last_error`. Use the event stream while a turn runs
 * and these calls between turns.
 *
 * Memory: every pointer returned by this library must be released with the
 * matching `*_free`. Handles returned by `kk_agent_new` /
 * `kk_conversation_new` are NULL on failure; call `kk_last_error` for the
 * reason. A conversation keeps what it needs from its agent alive, so agents
 * and conversations may be freed in either order. Never use a handle after
 * freeing it, and never free one from inside a callback. The `user_data`
 * pointers you pass to `kk_agent_new` must stay valid until the agent and all
 * of its conversations have been freed.
 *
 * Strings are UTF-8 and NUL-terminated in both directions. Structured data is
 * JSON, so adding a field never breaks an existing host binary.
 */

#ifndef KKAGENT_FFI_H
#define KKAGENT_FFI_H

#include <stdbool.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* ------------------------------------------------------------------------- */
/* Error codes                                                                */
/* ------------------------------------------------------------------------- */

#define KK_OK 0
#define KK_ERR_INVALID_ARGUMENT 1
#define KK_ERR_BUILD 2
#define KK_ERR_TURN 3
#define KK_ERR_BUSY 4
#define KK_ERR_PANIC 5

/* ------------------------------------------------------------------------- */
/* Opaque handles                                                             */
/* ------------------------------------------------------------------------- */

typedef struct KkAgent KkAgent;
typedef struct KkConversation KkConversation;

/* ------------------------------------------------------------------------- */
/* Callbacks                                                                  */
/* ------------------------------------------------------------------------- */

/*
 * Execute a host tool.
 *
 * `tool_name` and `input_json` are only valid for the duration of the call.
 * Return a NUL-terminated JSON object:
 *
 *     {"content": "...", "is_error": false}
 *
 * Use kk_result_ok / kk_result_err to build it. The buffer must stay valid
 * until the callback returns; the library does not free it.
 *
 * The callback runs on a library worker thread and must return before the turn
 * can continue.
 */
typedef const char *(*KkToolFn)(void *user_data,
                                const char *tool_name,
                                const char *input_json);

/*
 * Observe a turn.
 *
 * `event_json` is one JSON object with a "type" field:
 *
 *     {"type":"text","text":"..."}
 *     {"type":"thinking","text":"..."}
 *     {"type":"tool_call","id":"...","name":"...","input":{...}}
 *     {"type":"tool_result","id":"...","name":"...","output":"...","is_error":false}
 *     {"type":"interrupted"}
 *     {"type":"compacted","dropped_messages":12}
 *     {"type":"usage","input_tokens":1,"output_tokens":2,
 *      "cache_creation_input_tokens":0,"cache_read_input_tokens":0}
 *     {"type":"retrying","attempt":1,"reason":"...","wait_seconds":2}
 *     {"type":"question_asked","question_id":"...","text":"...",
 *      "options":[{"id":"...","label":"..."}],
 *      "allow_free_text":true,"allow_multiple":false}
 *     {"type":"turn_end"}
 *     {"type":"error","message":"..."}
 *
 * Answer a question with kk_conversation_answer_question / _cancel_question.
 * Exactly one turn_end or error is delivered last.
 */
typedef void (*KkEventFn)(void *user_data, const char *event_json);

/*
 * Decide whether a tool may run (permission_mode "manual" only).
 *
 * `request_json` is:
 *
 *     {"approval_id":"...","tool_name":"...","action":"...","input":{...}}
 *
 * Return one of:
 *
 *     "approve"           this call only
 *     "approve_always"    matching calls for the rest of the session
 *     "cancel"            stop the turn
 *     "reject:<reason>"   refuse; <reason> is shown to the model
 *
 * Any other answer (including NULL) is treated as a rejection.
 */
typedef const char *(*KkApprovalFn)(void *user_data, const char *request_json);

/* ------------------------------------------------------------------------- */
/* Building result strings                                                    */
/* ------------------------------------------------------------------------- */

/* Successful tool result. Free with kk_string_free. */
const char *kk_result_ok(const char *content);

/* Failed tool result; the model reads `content` as the error. */
const char *kk_result_err(const char *content);

/* Release a string returned by this library. NULL is a no-op. */
void kk_string_free(char *ptr);

/*
 * The most recent error on the calling thread, or NULL if there is none.
 * Free with kk_string_free.
 */
char *kk_last_error(void);

/* ------------------------------------------------------------------------- */
/* Agent                                                                      */
/* ------------------------------------------------------------------------- */

/*
 * Create an agent.
 *
 * config_json - model configuration:
 *
 *   {
 *     "providers": [
 *       {"name":"openai","type":"openai","api_key":"sk-...","base_url":null}
 *     ],
 *     "models": [
 *       {"alias":"gpt","provider":"openai","model":"gpt-4o-mini",
 *        "max_context_size":128000,"max_output_size":4096,
 *        "capabilities":["tool_use"]}
 *     ],
 *     "default_model":"gpt"
 *   }
 *
 *   `type` is one of "anthropic", "openai", "openai-responses", "google",
 *   "kimi". `max_context_size` drives automatic compaction; omit it to disable
 *   compaction. `capabilities` accepts "tool_use", "thinking", "image_in";
 *   an empty list means tools enabled and nothing else.
 *
 * tools_json - array of tools, or "[]" / NULL for none:
 *
 *   [{"name":"lookup","description":"...",
 *     "parameters":{"type":"object","properties":{}},
 *     "read_only":true}]
 *
 *   `parameters` is the JSON schema the model sees. `read_only` tools need no
 *   approval in manual mode. Every tool is dispatched to tool_cb.
 *
 * options_json - optional, or NULL:
 *
 *   {
 *     "working_dir":"/abs/path",
 *     "permission_mode":"manual",          // manual | auto | yolo
 *     "system_prompt":"You are ...",
 *     "max_steps_per_turn":16,
 *     "load_project_instructions":false,   // read AGENTS.md from working_dir
 *     "persist_sessions":false             // keep sessions under ~/.kkagent
 *   }
 *
 * Free the result with kk_agent_free. NULL means failure; see kk_last_error.
 */
KkAgent *kk_agent_new(const char *config_json,
                      const char *tools_json,
                      const char *options_json,
                      KkToolFn tool_cb,
                      void *tool_user_data,
                      KkEventFn event_cb,
                      void *event_user_data,
                      KkApprovalFn approval_cb,
                      void *approval_user_data);

/* Free an agent. Its conversations keep working and may be freed before or after. */
void kk_agent_free(KkAgent *agent);

/* Number of registered tools, or a negative error code. */
int kk_agent_tool_count(const KkAgent *agent);

/*
 * The model alias new conversations start on.
 * Free with kk_string_free. NULL on failure.
 */
char *kk_agent_default_model(const KkAgent *agent);

/* ------------------------------------------------------------------------- */
/* Conversation                                                               */
/* ------------------------------------------------------------------------- */

/*
 * Start a conversation. `model_alias` may be NULL to use the agent default.
 * The conversation holds its own reference to the agent's runtime and
 * callbacks, so it may outlive the agent handle.
 * Free the result with kk_conversation_free.
 */
KkConversation *kk_conversation_new(const KkAgent *agent, const char *model_alias);

/*
 * Free a conversation. A call still running on another thread keeps it alive
 * until it returns; the handle must not be used after this, nor freed from
 * inside a callback.
 */
void kk_conversation_free(KkConversation *conversation);

/*
 * Send a user message and run the turn to completion, blocking the caller.
 *
 * Events reach the agent's event callback, on the calling thread, before this
 * returns. From inside that callback, only kk_conversation_interrupt and the
 * question calls may be used on this conversation (see "Threading" above).
 * Returns KK_OK,
 * KK_ERR_BUSY when a turn is already running on this conversation, KK_ERR_TURN
 * when the turn failed (see kk_last_error), or another negative code.
 */
int kk_conversation_send(KkConversation *conversation, const char *text);

/*
 * Interrupt the running turn. Safe from any thread, including while
 * kk_conversation_send is blocking on another.
 */
int kk_conversation_interrupt(const KkConversation *conversation);

/*
 * Cumulative token usage:
 *   {"input_tokens":N,"output_tokens":N,"cache_creation_input_tokens":N,
 *    "cache_read_input_tokens":N}
 * Between turns only: NULL while a turn runs (the "usage" event carries the
 * same numbers then). Free with kk_string_free. NULL on failure.
 */
char *kk_conversation_usage(const KkConversation *conversation);

/*
 * Message history as a JSON array of {"role":"...","content":[...]} in the
 * model's own shape. Between turns only: NULL while a turn runs.
 * Free with kk_string_free. NULL on failure.
 */
char *kk_conversation_messages(const KkConversation *conversation);

/*
 * Switch the model alias used from the next turn on. KK_ERR_BUSY while a turn
 * runs.
 */
int kk_conversation_set_model(KkConversation *conversation, const char *alias);

/* ------------------------------------------------------------------------- */
/* Context window and compaction                                             */
/* ------------------------------------------------------------------------- */

/*
 * Current context-window usage:
 *
 *   {"used_tokens":12000,"max_tokens":128000,"reserved_output_tokens":50000,
 *    "remaining_tokens":66000,"fill_ratio":0.15,"estimated":true}
 *
 * `max_tokens`, `remaining_tokens` and `fill_ratio` are absent when the model
 * declares no context window. No provider call: safe to poll after every turn.
 * Between turns only: NULL while a turn runs (reason in kk_last_error).
 * Free with kk_string_free. NULL on failure.
 */
char *kk_conversation_context_usage(const KkConversation *conversation);

/*
 * Compact the history now.
 *
 * `instruction` may be NULL, or steer what the summary keeps. On KK_OK `*report`
 * (when `report` is not NULL) receives:
 *
 *   {"dropped_messages":42,"kept_user_messages":3,
 *    "summarizer_model":"fast","summary":"..."}
 *
 * Free it with kk_string_free. Returns KK_ERR_BUSY when a turn is running.
 */
int kk_conversation_compact(KkConversation *conversation,
                            const char *instruction,
                            char **report);

/* ------------------------------------------------------------------------- */
/* Model questions                                                           */
/* ------------------------------------------------------------------------- */

/*
 * Answer a `question_asked` event. Safe from any thread, including while
 * kk_conversation_send is blocking on another.
 *
 * `selected_json` is a JSON array of option ids ("[]" or NULL for free text);
 * `free_text` may be NULL.
 */
int kk_conversation_answer_question(const KkConversation *conversation,
                                    const char *question_id,
                                    const char *selected_json,
                                    const char *free_text);

/* Dismiss the question; the model is told it was cancelled. */
int kk_conversation_cancel_question(const KkConversation *conversation,
                                    const char *question_id);

#ifdef __cplusplus
} /* extern "C" */
#endif

#endif /* KKAGENT_FFI_H */
