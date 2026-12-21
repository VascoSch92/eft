Run this:

```sh
cargo test --workspace --locked
for f in *.rs; do echo "$f"; done
```

Then this, which has a line far longer than the screen is wide so that it has to be shown somehow:

```
a_very_long_identifier_that_does_not_fit = another_very_long_identifier_that_does_not_fit_either
    indented
```
