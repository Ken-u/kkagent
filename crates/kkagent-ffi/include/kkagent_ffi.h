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
 * that read or change the conversation - usage, messages, restore_messages,
 * context_usage, set_model, compact - never wait for the turn: they return NULL / KK_ERR_BUSY at once,
 * with the reason in `kk_last_error`. Use the event stream while a turn runs
 * and these calls between turns.
 *
 * Memory: every pointer returned by this library must be released with the
 * matching `*_free`, except the buffers kk_result_ok / kk_result_err build for
 * a tool callback to return (the library owns those). Handles returned by `kk_agent_new` /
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
#include <stddef.h>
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
/* The library no longer wants this HTTP response (see "Host HTTP transport"). */
#define KK_ERR_CANCELLED 6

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
 * Return a buffer from kk_result_ok / kk_result_err (the library owns it, see
 * below), a static string, or one of your own that stays valid until the next
 * callback on this thread. The library reads it as soon as the callback
 * returns and never frees it. NULL is an empty successful result.
 *
 * The callback runs on a library thread of its own, never on the thread that
 * drives the turn, so a slow tool delays that tool only; the turn itself
 * still waits for it to return.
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

/*
 * Successful tool result, to return straight from a tool callback.
 *
 * The buffer belongs to the library: it stays valid until the next
 * kk_result_ok / kk_result_err call on the same thread, which is long enough
 * because the library reads it the moment the callback returns. Do NOT free
 * it (kk_string_free is for strings the library hands you as `char *`).
 */
const char *kk_result_ok(const char *content);

/* Failed tool result; the model reads `content` as the error. Same ownership
 * as kk_result_ok. */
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
 *     "data_dir":"/abs/path",              // scratch files, on demand (see below)
 *     "audit_log":"/abs/path/audit.jsonl", // one record per tool call; none by default
 *     "enable_questions":false,            // give the model the question tool
 *     "max_attempts_per_step":10,          // model-call attempts before the turn fails
 *     "retry_base_delay_seconds":1,        // base of the exponential retry delay
 *     "compaction":{"auto":true,"trigger_ratio":0.85,
 *                   "reserved_output_tokens":50000}
 *   }
 *
 *   The library keeps no session records and opens no database: save
 *   kk_conversation_messages() after a turn and hand the history back with
 *   kk_conversation_restore_messages() (the removed "persist_sessions" option
 *   is rejected rather than ignored). A plain conversation writes no file at
 *   all; `data_dir` is where the scratch files of one that must (snapshots
 *   before a file edit, oversized tool output) go - created on demand and
 *   deleted with the conversation. Without it the OS temp dir is used, so a
 *   mobile app should set it. Nothing is audited unless `audit_log` names a
 *   file. Errors retrying cannot fix (an invalid API key, a rejected request)
 *   fail at once, whatever max_attempts_per_step says.
 *
 *   Without "system_prompt" the agent gets a short neutral one (it is not a
 *   coding assistant unless you say so); a custom prompt still gets a header
 *   with the working directory and date.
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
 * Replace the history with `messages_json`, an array in the shape
 * kk_conversation_messages returns and the host saved, so a conversation can
 * continue after a restart. Pass a history that ends on a complete exchange
 * (no assistant tool call still waiting for its result).
 *
 * KK_OK; KK_ERR_INVALID_ARGUMENT for text that is not such an array (the
 * history is left as it was); KK_ERR_BUSY while a turn runs.
 */
int32_t kk_conversation_restore_messages(KkConversation *conversation,
                                         const char *messages_json);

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
 *   {"used_tokens":12000,"max_tokens":128000,"window_declared":true,
 *    "reserved_output_tokens":50000,"remaining_tokens":66000,
 *    "fill_ratio":0.15,"estimated":true}
 *
 * `used_tokens` is the size of the next request (system prompt, tool schemas
 * and history) in the loop's own accounting, and `max_tokens` the window the
 * compaction decision uses, so this moves exactly when automatic compaction
 * would trigger. `window_declared` is false when the model config sets no
 * `max_context_size`: `max_tokens` is then the loop's assumed 200000, not the
 * model's real window. `estimated` is true until a provider response supplied
 * a measured count. No provider call: safe to poll after every turn.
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

/* ------------------------------------------------------------------------- */
/* Host HTTP transport                                                        */
/* ------------------------------------------------------------------------- */

/*
 * The library calls the model over HTTPS with a built-in client (cargo feature
 * `http`, on by default). A build without it (`--no-default-features`: no TLS
 * library, no C toolchain) has no way to reach the network on its own, and
 * neither does a host that wants its calls to go through URLSession, OkHttp or a
 * proxy client. Both install one callback that carries every model call:
 * the library builds the request and parses the answer, the host moves bytes.
 *
 * The callback is synchronous and runs on a worker thread of the library, so
 * it may block until the exchange is over. For each call it must
 *
 *   1. perform the POST described by `request_json` and `body`;
 *   2. call kk_http_response_start once, with the status and the headers;
 *   3. call kk_http_response_chunk for each piece of the body as it arrives
 *      (streaming: tokens reach the agent as they are produced);
 *   4. return 0 once the body is complete, or non-zero on failure after
 *      kk_http_response_fail has said why.
 *
 * `response` is only valid until the callback returns; the three
 * kk_http_response_* functions may be called from any thread meanwhile (a
 * URLSession delegate queue, say). Redirects, proxies and certificate checks
 * are the host's business.
 */
typedef struct KkHttpResponse KkHttpResponse;

/*
 * `request_json`:
 *   {"url": "https://...",
 *    "headers": {"authorization": "Bearer ...", "content-type": "..."},
 *    "timeouts": {"connect_ms": 30000, "read_idle_ms": 180000, "total_ms": null}}
 * `null` means no limit; enforce what you can. `body` is the request body (JSON,
 * or a multipart form for file uploads). Both are valid for the call only.
 * Return 0 for a complete response, non-zero for a failure.
 */
typedef int (*KkHttpFn)(void *user_data,
                        const char *request_json,
                        const uint8_t *body,
                        size_t body_len,
                        KkHttpResponse *response);

/*
 * Send the status and headers; call once, before any chunk. `headers_json` is a
 * JSON object, {"content-type": "text/event-stream"}, whose values are strings
 * or arrays of strings; NULL means none. Returns KK_OK, KK_ERR_INVALID_ARGUMENT
 * (bad status or headers, or already started) or KK_ERR_CANCELLED.
 */
int kk_http_response_start(KkHttpResponse *response, int status, const char *headers_json);

/*
 * Send the next piece of the body (copied before this returns). Blocks while the
 * library is behind. Returns KK_OK to carry on, or KK_ERR_CANCELLED when the
 * library has stopped listening (the turn was interrupted): abort the request
 * and return from the callback.
 */
int kk_http_response_chunk(KkHttpResponse *response, const uint8_t *data, size_t len);

/* Say why the request failed; call before returning non-zero from the callback.
 * The message ends up in the error the agent reports. */
void kk_http_response_fail(KkHttpResponse *response, const char *message);

/*
 * Carry every model call of this process through `callback` instead of the
 * built-in client; NULL goes back to the built-in client. Process-wide, and it
 * applies to agents that already exist. `user_data` must stay valid until the
 * callback is replaced or cleared and no turn is running.
 */
int kk_set_http_transport(KkHttpFn callback, void *user_data);


#ifdef __cplusplus
} /* extern "C" */
#endif

#endif /* KKAGENT_FFI_H */
