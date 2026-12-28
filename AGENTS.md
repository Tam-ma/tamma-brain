# Instructions for coding agents

## Reviews, documentation and choices

### Reviews

- Astra (`gpt-6.3-astra`), GLM and Kimi (`opencode-go/kimi-k3.1-pro`) review every change. GLM and Kimi run through OpenCode. GLM 5.4 (`opencode-go/glm-5.4`) reviews code; GLM 5.3 (`opencode-go/glm-5.3`) reviews flows and documentation. If a change has both, each reviews its part, and together they count as the GLM review. The report names the version.
- Each reviews alone, without the other reviews and without the author's opinion. Reviewers change nothing.
- The reviewer who raises a finding says whether it is serious. Every finding of the three reviews is fixed, or answered with a reason. A serious finding stays open until a review of the final commit confirms that it is resolved.
- Before a merge: All three reviews exist for the exact commit being merged, and none has an open serious finding. A missing, broken-off or refused review counts as not passed. All checks are green. There is no fixed number of rounds. Other rules of the repository still apply.
- If the repository asks for a command at the start, in a new area or before finishing, and a reviewer has no shell, the responsible agent runs it. Every reviewer gets the same output, without review findings, the author's opinion or anything that is not allowed in a prompt.
- A free model that keeps no data may read as an extra. Its findings are only hints. The responsible agent checks them separately and keeps them out of the three reviews. It never counts as one of them.
- If a model needed for a review or for documentation is unavailable, refuses, or its limit is used up, say which model and which task are affected. Then wait, or ask the person who asked for the work. Never replace a model silently.

### Documentation

- Documentation for readers of the repository (README, docs, guides) is written with OpenCode, by default with GLM 5.3. The responsible agent supplies the facts and copies the result into the change. Kimi and the responsible agent both check it against the code.

### How OpenCode is run (for reviews and for documentation)

- OpenCode acts without asking. Run it only in a throwaway copy or worktree of the commit, without untracked files. The copy alone is no protection: for that run, also set OpenCode's permission rules to match the rules below.
- Always start it with `--standalone`, also for helper commands such as `opencode models`, and never from the home folder.
- Never let it push or merge. Its tools get no access to servers and no credentials. The key for the model stays outside its reach.
- For reviews: read-only, no edits and no shell.
- At the end, stop only the OpenCode process you started, also when it runs in the background.
- Prompts contain no secrets, keys, server addresses or customer data.

### Choices

- Keep a running list of your own taste and design choices that the task did not specify, each with the other options you considered. Give it to the person who asked for the work when it is finished.
- Leave security details out of anything public.
