# The screen

`eft` with no command opens its screen:

<div class="screen"><pre><code>     <i class="gill">e</i><i class="lid">f</i><i class="skin">t</i>
                                                                                        [⚙]
<i class="gill">▀▄█</i> ╭ Archive ─────────────────────────────────╮╭ Data ────────────────────────────────────╮
 <i class="skin">▄▄▄</i>│ 4 conversations                          ││ 3 trajectories                           │
<i class="skin">██▀▀</i>│ 4 this week                              ││ 1 env                                    │
<i class="skin">████</i>│                                          ││ 0 RL envs                                │
<i class="skin">██▀▀</i>╰──────────────────────────────────────────╯╰──────────────────────────────────────────╯
<i class="skin">▀███</i>╭ Versions ────────────────────────────────╮╭ Plugins ─────────────────────────────────╮
 <i class="gill">▄▄</i> │ 2 versions                               ││ 3 plugins                                │
<i class="gill">▀ ▀</i> │ eft 0.1.0 · yours aaaaaaaa               ││ 2 active                                 │
    │ 1 fork · not all committed               ││ 1 missing                                │
    ╰──────────────────────────────────────────╯╰──────────────────────────────────────────╯

    ╭ New conversation ────────────────────────────────────────────────────────────────────╮
    │ ❯ What should eft do?                                                                │
    ╰ /w/app ──────────────────────────────────────────────────────────────────────────────╯

      Pinned                        Needs you                     Recent
      none                          none                          Sort the photos         3h
                                                                  Write a parser for da…  1d
                                                                  Fix the build           3d

          n new chat   ←→↑↓ choose   enter open   s settings   r read again   q leave</code></pre></div>

The box is ready to type in. `Enter` starts the conversation, and `Tab`
changes the folder it works in. The last row always says which keys work now,
and a click works too.

## The cards

| Card | What is there |
|---|---|
| **Archive** | your conversations, to read or go on with |
| **Data** | what the conversations give to train the agent on |
| **Versions** | the versions of the agent, drawn as git branches |
| **Plugins** | the plugins of the version that runs, on or off |

`↑` goes from the box to the cards, the arrows choose one and `Enter` opens
it. Once you are out of the box, `1` to `4` open them directly.

## The lists under the box

Each conversation is in one list only:

- **Pinned**: those you pinned.
- **Needs you**: those that wait for an answer from you, and for a day those
  that failed, were cut off or ran out of budget.
- **Recent**: the latest others.

`↓` goes from the box to the lists.

## Keys

These work when you are not typing in the box:

| Key | What it does |
|---|---|
| `n` | go to the box, for a new conversation |
| `Enter` | open, or go on with a conversation |
| `p` | pin a conversation, or take the pin off |
| `R` | rename a conversation |
| `s` | open the [settings](settings.md), as a click on `[⚙]` does |
| `r` | read everything again |
| `Esc` | go back |
| `q` | leave |

## Archive

`Enter` goes on with a conversation and `→` reads it. While you read, `↑` and
`↓` go from part to part, `Space` opens or closes one, `a` opens or closes
all, and `n` and `p` go to the next or previous turn.

`D` deletes a conversation for good, once you say yes: its log, its name, and
the messages, outputs and files that no other conversation has too.

To copy text, drag over it.

## Plugins

The plugins are drawn as the steps of a turn, from the context to the tools.
Under them are the steps of [training](../harness/learning.md). Choose one to
see what it is and what it did.

## Data

The page has three columns, and each is made from the one before it:

- **Trajectories**: what the agent did in a conversation.
- **Envs**: the files that conversation started from. eft keeps them for each
  conversation, but not when the folder holds eft's own store, as your home
  folder does.
- **RL envs**: an env with a task and a check that says whether the task was
  done. There is no way to name these yet, so the column is empty.
