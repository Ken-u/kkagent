# Android 接入

`kkagent-ffi` 可以交叉编译成 Android 的 `.so`，通过 JNI 调用。IPC 不是必需项，所以**不需要额外进程，也不需要 Rust 工具链进入 Gradle 构建**。

```text
Android App（Kotlin/Java）
   │  JNI（或 Java 22+ FFM）
   ▼
libkkagent_ffi.so（每个 ABI 一个）
   ▼
agent loop / 上下文管理 / 压缩 / 权限链
   └── 你的工具（Kotlin 回调）
```

## 前置条件

```bash
rustup target add aarch64-linux-android armv7-linux-androideabi \
                  x86_64-linux-android i686-linux-android
export ANDROID_NDK_HOME=$HOME/Library/Android/sdk/ndk/27.0.12077973
```

NDK r25+。脚本按 `ANDROID_NDK_HOME` → `ANDROID_NDK_ROOT` → 标准 SDK 路径下最新的 `ndk/*` 查找。

## 构建

```bash
./scripts/build-android.sh                    # 四个 ABI 全建
./scripts/build-android.sh --abi arm64-v8a    # 只建一个，开发时快
ANDROID_API_LEVEL=26 ./scripts/build-android.sh
```

产物是标准的 jniLibs 布局，直接把目录接到你的模块：

```text
sdk/android/src/main/jniLibs/
├── arm64-v8a/libkkagent_ffi.so
├── armeabi-v7a/libkkagent_ffi.so
├── x86_64/libkkagent_ffi.so
├── x86/libkkagent_ffi.so
└── kkagent_ffi.h
```

```kotlin
android {
    sourceSets["main"].jniLibs.srcDir("path/to/sdk/android/src/main/jniLibs")
}
```

## 为什么这套依赖能在 Android 上编过

| 依赖 | Android 上的情况 |
|---|---|
| TLS | 用 **rustls + ring**，不是 OpenSSL —— 不需要为每个 ABI 交叉编译 OpenSSL；不需要 cmake / NASM。要连 ring 都不要：`KKAGENT_FFI_FLAGS=--no-default-features ./scripts/build-android.sh`，由 App 用 OkHttp 通过 `kk_set_http_transport` 送请求（见 [docs/sdk.md](../../docs/sdk.md)「自带网络层」） |
| 图片处理 | `image` 是可选 feature（默认开）；`--no-default-features` 时不编译图片编解码库，已在大小限制内的图片原样透传 |
| SQLite | **不在依赖树里**：SDK 和 C ABI 默认不带数据库（`sqlite` 是可选 feature，`scripts/check-portable-core.sh` 在 CI 里守着），没有 SQLite 要交叉编译 |
| 平台代码 | 平台相关分支用 `cfg(unix)` / `cfg(windows)` 隔离，Android 走 unix 分支 |

## JNI 层该怎么写

C ABI 的边界只有字符串和 JSON（见 `crates/kkagent-ffi/include/kkagent_ffi.h`），所以 JNI glue 很薄：

1. **工具回调**：`KkToolFn` 收到 `tool_name` + `input_json`，进 Kotlin 执行，返回
   `{"content":"...","is_error":false}` 的 UTF-8 字符串。结果用 `kk_result_ok` / `kk_result_err` 构造，
   直接作为回调返回值：缓冲区归库所有、**不要 free**（到同线程下一次 `kk_result_*` 调用前有效，库在回调返回时就读走了）。
   - 回调在库的一个专用线程上（不是驱动这一轮的线程），**不能持有 JNI `JNIEnv` 跨调用**：用 `JavaVM::AttachCurrentThread` 自己取环境。
   - 需要回到主线程时用 `Handler`/协程调度，但**必须等结果拿到再返回**（回调是同步的）。慢工具只拖慢它自己。
2. **事件回调**：`KkEventFn` 收 JSON，直接投给 UI 层解析。
3. **问与答**：`question_asked` 事件带 `question_id`，回答走
   `kk_conversation_answer_question`，**可以从任意线程调用**（不碰会话锁）。
4. **中断**：`kk_conversation_interrupt` 同样线程安全，是用户点「停止」的实现。
5. **网络（可选）**：`kk_set_http_transport` 装一个 `KkHttpFn`，让所有模型请求走 OkHttp（系统代理、证书、网络安全配置都照常生效），
   这样甚至可以用 `--no-default-features` 构建，库里没有 TLS 库。回调同步、在库的工作线程上执行：
   用 `AttachCurrentThread` 取 `JNIEnv`，按 `request_json`（url / headers / timeouts）和 `body` 发 POST，
   `kk_http_response_start` 回送状态码与响应头，再对每一段响应体调 `kk_http_response_chunk`（边读边送，流式输出靠它），
   读完返回 0；失败先 `kk_http_response_fail` 说明原因再返回非 0。`kk_http_response_chunk` 返回 `KK_ERR_CANCELLED`
   就取消 OkHttp 的 `Call` 并返回。状态码要如实回送（401 等立即失败，429/5xx 才重试）。

最简 Kotlin 形状：

```kotlin
class Agent(private val handle: Long) : AutoCloseable {
    fun send(text: String, onEvent: (JSONObject) -> Unit): Int {
        eventSink = onEvent
        return nativeSend(handle, text)
    }
    fun interrupt() = nativeInterrupt(handle)
    fun compact(instruction: String?): String? = nativeCompact(handle, instruction)
    fun contextUsage(): JSONObject? = nativeContextUsage(handle)?.let(::JSONObject)

    override fun close() = nativeFree(handle)

    private external fun nativeSend(handle: Long, text: String): Int
    private external fun nativeInterrupt(handle: Long): Int
    private external fun nativeCompact(handle: Long, instruction: String?): String?
    private external fun nativeContextUsage(handle: Long): String?
    private external fun nativeFree(handle: Long)
}
```

## 上下文与压缩

和 Swift 一样（见 [../swift/README.md](../swift/README.md#上下文与压缩)），同一套 C 接口：

- `kk_conversation_context_usage` —— 每轮后刷新 UI 的窗口占用条，不调模型。
- `kk_conversation_compact(conversation, instruction, &report)` —— 主动压缩。
- `options_json` 的 `compaction.auto=false` —— 关掉自动压缩，完全自己控制时机。

移动端建议：**保留自动压缩**（省电、避免请求被拒），只在用户显式操作时用 `kk_conversation_compact`。

## 数据目录与恢复

库不保存会话记录、不开数据库、不读写 `~/.kkagent`：对话历史由你在每轮后用 `kk_conversation_messages` 自己落库，重启后用 `kk_conversation_restore_messages` 接着聊。`options_json` 里建议设置 `"data_dir"`（例如 `context.cacheDir`）：只有编辑文件前的快照、超大工具输出这类场景才会往里写临时文件，按需创建、对话结束即删；不设则用系统临时目录，在 Android 上那不一定可写。审计日志默认关闭，要用就设 `"audit_log"`。

App 被杀后恢复对话：平时用 `kk_conversation_messages` 把历史存下来，重启后新建 conversation，再用
`kk_conversation_restore_messages(conversation, json)` 放回去。

## 包体积

release 静态链接进 `.so`，单个 ABI 大约 10–20 MB（含 rustls 根证书）。如果要压：

- `[profile.release]` 里加 `lto = true`、`strip = true`、`codegen-units = 1`；
- 只发 `arm64-v8a`（Google Play 的 ABI split 本身就按需分发）；
- 用 `cargo-ndk` 的 `--strip`。

## 验证现状

脚本在本仓库的 macOS 开发机上**只验证了 NDK 探测与报错路径**（这台机器没装 NDK）。四个 ABI 的实际编译请在装了 NDK 的环境跑一次；`kkagent-ffi` 本身只依赖 `cfg(unix)` 分支，没有 Apple 专有 API。
