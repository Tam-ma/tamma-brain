# Instructions for coding agents

## Reviews, documentation and choices

### Reviews

- Every change is reviewed by three models: Astra (`gpt-6.3-astra`, through Codex), GLM (`opencode-go/glm-5.4`, through OpenCode) and Kimi (`opencode-go/kimi-k3.1-pro`, through OpenCode).
- Each reviews alone, from the same brief, without the other reviews and without the author's opinion.
- Every finding is fixed, or answered with a reason in the pull request.
- A pull request merges only when none of the three has an open serious finding on the final commit, and all checks are green. There is no fixed number of rounds.

### Documentation

- Documentation is written with OpenCode, by default with GLM. Kimi and the agent responsible for the change both check it against the code.

### How OpenCode is run

- OpenCode does not reliably ask before it acts. Run it only in a throwaway copy or worktree of the commit.
- For reviews it is read-only: no edits and no shell. It never pushes, merges or reaches a server, and gets no credentials.
- When finished, end only the process you started.
- Prompts contain no secrets, keys, server addresses or customer data.
- If a model is unavailable or its limit is used up, say so and wait, or ask the person responsible. Never replace it silently with another model.

### Choices

- Keep a running list of taste and design decisions that the task did not specify, each with the other options that were considered. Give the list to the person who asked for the work when it is finished. Security details do not go into a public list.
