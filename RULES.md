# Rules

Comments, and two error messages, cite the design's rules by these codes.
The architecture repo explains them at length.

## A: deciding on a call

- **A1** The kernel has a base decision of its own, so a call with no votes is not simply allowed.
- **A2** A vote that crashed, timed out or is malformed counts as deny.
- **A3** An abstention counts as allow: it loosens nothing, since the strictest vote wins.
- **A4** What runs is exactly what was decided on. A changed call is decided again.
- **A5** Only plugins of a kind that imports the gateway can ask for an effect. Today that is tools.
- **A6** Your yes counts only when the decision is ask. It never lifts a deny.

## C: checks and control

- **C2** A check may live outside eft, but eft calls it and records the answer. No answer is a failed check.
- **C4** The agent can't change the checks, nor your settings for training. You change them, and every change is a commit.
- **C5** You can always stop the agent.

## F: the log's format

- **F1** An event holds metadata. Contents, such as messages, arguments and outputs, are blobs it refers to.
- **F2** Each line holds the hash of the line before it, so an edited line shows.
- **F4** Redacting deletes a blob and logs that it did. No line is rewritten.
- **F5** Formats only grow. Readers ignore fields and kinds they don't know.
- **F6** The log is the only truth. Any other file can be rebuilt from it.

## I: the kernel and its plugins

- **I1** Every model request can be rebuilt from the log.
- **I2** A projection is a pure function of the log. It can't act.
- **I3** Every effect goes through the gateway.
- **I4** The strictest vote wins: deny, then ask, then allow. One more policy can only tighten.
- **I5** A plugin gets only the capabilities its kind allows.
- **I6** A version of the agent is one git commit: its plugins and its settings.
- **I7** What is not declared gets the strictest default.

## L: the loop

- **L1** No call runs without a grant.
- **L2** Log first: a call is logged before it runs, and its result after.
- **L3** Results are logged in the order the model made the calls.
- **L4** The budget is checked before every model call.
- **L5** A steer lands only between steps, and never answers an ask.
- **L6** A turn ends only by the continue rule. One that a crash cut short is found and resumed.
- **L7** A call that starts early, while the model still writes, skips no check.

## O: watching a conversation

- **O1** An event is published only once it is safely in the log.
- **O2** Events are numbered without gaps, so a reader can go on from any number.
- **O3** A slow reader never slows the agent. It is told that it fell behind, and catches up from the log.

## P: declaring

- **P1** A call that doesn't say what it touches is treated as touching everything.

## T: training

- **T1** What is in the kernel tier is never trained: no candidate changes it, whatever your recipe says.
- **T3** The search for a better agent learns one bit from the gate's conversations: accepted or not.
- **T5** Every conversation is in one of four windows, in the order of time: train, dev, gate, and a test window of the newest that is never shown.

## V: the states of a call, and of a candidate

A candidate is a change to the agent that goes to the gate.

- **V1** Only a call that is asking takes an answer, and only a candidate that is.
- **V2** Every ask has a deadline. With no answer by then, the call is refused, and the candidate rejected.
- **V3** A call you edit is declared and decided again. A candidate that was changed is decided again too, never on the old verdict.
- **V4** Every call reaches exactly one final state, and it is logged. So does every candidate.
- **V5** A stop reaches every call that has not ended, and every candidate that has not.
- **V6** The search is told why a change was rejected, except at the gate, where it learns only that it was (T3).

## W: waiting

- **W1** Every wait has a deadline.
- **W2** A call takes all its claims at once, before it starts.
- **W3** A subagent's claims lie inside those of the call that started it.
