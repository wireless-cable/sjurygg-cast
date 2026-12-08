# Contributing to sjurygg

## Report a bug or ask for a feature

Open an [issue](https://github.com/wireless-cable/sjurygg-cast/issues/new/choose) and select the form that applies. For a
security problem, do not open an issue: follow [SECURITY.md](SECURITY.md).

## Send a change

1. Open an issue first for a large change, so that the maintainers can agree with the plan before you do the work.
2. Build sjurygg and run the gate as [DEVELOPING.md](DEVELOPING.md) tells you. The gate must pass.
3. Open a pull request against `main`. Fill in the checklist of the template.

The maintainers apply each accepted change by hand in their next release of the code, and they then close the pull
request. The commit includes a `Co-authored-by` line with the name and email address of your commit, so that you
get credit. Do not merge the pull request yourself.

## Rules for a change

- Each change to the behaviour has a test. [DEVELOPING.md](DEVELOPING.md#test-levels) gives the test levels.
- A change to a requirement in [REQUIREMENTS.md](REQUIREMENTS.md) needs the agreement of the maintainers in an
  issue first. Never change or use again the ID of a requirement.
- Write the documents in plain English, with short sentences and active verbs.
- Your change has the licence of the project: [GPL-3.0-or-later](LICENSE).
