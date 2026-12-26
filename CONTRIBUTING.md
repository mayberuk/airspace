# Contributing to airspace

Thank you for helping. airspace has one maintainer, so these rules are here to keep reviews quick.

## What is welcome

Bug reports, fixes, tests, clearer documents and ideas for features are all welcome.

## Start with an issue

For anything beyond a small fix, open an issue first. We can agree on the approach before you spend
time on code.

## One problem per pull request

Keep each pull request to one problem. Two unrelated fixes are two pull requests.

## Set up

```sh
sh tests/tooling/setup.sh
just check
just tooling
```

The first command installs `just` and the other cargo tools if you lack them, and names any system
package that is missing. It needs `cargo` and `rustup`, from [rustup.rs](https://rustup.rs).

## Tools you need

- git
- just
- stable Rust, with rustfmt and clippy
- cargo-nextest
- cargo-deny
- cargo-machete
- jq
- python3
- bubblewrap
- shellcheck
- Google Chrome, optional, for the browser test

On Ubuntu, `bwrap` may need its AppArmor profile before it can run.

## Say how you tested it

Put the commands you ran and what they printed in the pull request. If something could not be
tested, say so.

## Sign off your commits

Every commit carries a `Signed-off-by` line with the author's email address. With it you certify the
[Developer Certificate of Origin](https://developercertificate.org/): you wrote the change, or you
have the right to submit it.

```sh
git commit -s
```

To sign off commits you have already made, run `git rebase --signoff main`.

CI does not check merge commits for sign-off. New code that you write while resolving a conflict
still needs it, so finish such a merge with `git commit -s`.

## AI help

AI help is welcome when you say so: name the tool and what it did. A named person must have read,
run and understood every line, and that person answers the review comments themselves.

## What the machine checks and what people judge

CI checks what a program can decide: formatting, lints, tests, packaging, the documents against
the real `aspc`, and leaked secrets. On pull requests from forks it also checks the sign-off and
the fields of the pull request template.

People judge the rest: whether the change is wanted, whether the design fits, and whether the tests
would catch a real mistake.

Improvements to the checks are welcome too. A pull request that changes `.github/`, the `justfile`,
or any script or test tool that CI runs controls the checks that judge it, so it is never merged on
a green check alone: a maintainer reads its diff first.

## Your pull request

Fill in every field of the template. A pull request that ignores these rules is closed without a
review. That is no judgement of you: read this page again and you are welcome to open a new one.

If you fix only the description, close and reopen the pull request so that the check runs again.

If you are not a member of this repository, CI starts only after a maintainer approves the run.
This holds for every pull request, not only your first.

## License

Contributions are licensed under [AGPL-3.0-only](LICENSE). You keep the copyright to what you write.
