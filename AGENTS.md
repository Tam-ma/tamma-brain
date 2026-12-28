# Instructions for coding agents

## Reviews, documentation and choices

### Reviews

- Astra, GLM and Kimi review every change: Astra (`gpt-6.3-astra`) through Codex, GLM (`opencode-go/glm-5.4`) and Kimi (`opencode-go/kimi-k3.1-pro`) through OpenCode.
- Each reviews alone, without the other reviews and without the author's opinion. Reviewers change nothing.
- Every finding is fixed, or answered with a reason. An answer alone does not close a serious finding; the reviewer's look at the final commit does.
- A pull request merges only after all three have reviewed the final commit, none of them has an open serious finding, and all checks are green. A missing review counts as not done. There is no fixed number of rounds.
- A reviewer without a shell can't run commands that a repository asks for at the start of a session. The responsible agent runs them first and puts the relevant results into the brief.

### Documentation

- Documentation is written with OpenCode, by default with GLM 5.4. The responsible agent supplies the facts and copies the result into the change. Kimi and the responsible agent both check it against the code.

### How OpenCode is run (applies to reviews and to writing)

- OpenCode acts without asking. Run it only in a throwaway copy or worktree of the commit. The copy alone is no protection: set its permission rules too.
- Never let it push, merge or reach a server. Give it no credentials except its own model access.
- For reviews: read-only, no edits and no shell.
- At the end, stop every process your run started, also one in the background, and nothing else.
- Prompts contain no secrets, keys, server addresses or customer data.
- If a model is unavailable or its limit is used up, say so and wait, or ask the person responsible. Never replace it silently.

### Choices

- Keep a running list of your own taste and design choices that the task did not specify, each with the other options you considered. Give it to the person who asked for the work when it is finished. Leave security details out of anything public.
