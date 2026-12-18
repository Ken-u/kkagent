---
"kkagent": patch
---

Tool behaviour fixes found by auditing the session logs:

- `TaskOutput` `block=true` waits up to ten minutes instead of two, and the
  anti-polling reminder can finally fire (its 120s window was cleared by the
  very cap that ended each wait).
- `AskUserQuestion` is schema-checked like every other tool; the malformed
  `options`-as-a-string shape that produced a bare "Missing 'question'" is
  now normalised (recovers 15 of the 16 logged cases).
- `Read` accepts `file` / `filepath` / `pathname` besides `file_path`, and a
  leading `~` expands to the home directory in Read, Grep, Glob and Edit.
- `Edit` lists the candidate lines when `old_string` matches more than once
  (up to five), and identical `old_string`/`new_string` is a no-op success
  rather than an error — but only when the text is actually present.
- Removed the Bash route hint and the batching reminder: measured against the
  full session history, neither changed behaviour (the hint was followed 2.6%
  of the time). `[model_profiles.*.behavior]` is dropped by a v2→v3 config
  migration.
- A foreground `Bash` command now detaches to the background when a steer
  arrives, so the input reaches the model immediately instead of waiting out
  the command. A 1.5s grace window lets a fast command still report its real
  result.
