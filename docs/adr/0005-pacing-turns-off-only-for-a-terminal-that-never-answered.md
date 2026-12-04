# Pacing turns off only for a terminal that never answered

`AckPacer` holds passes back while frames are unanswered, so it needs a rule for a reply
that never comes. Until the terminal has answered once, the pacer gives up on a frame after
1 s, and three such timeouts in a row turn pacing off, because that terminal never answers.
Once the terminal has answered, the pacer waits up to 5 s per frame and pacing stays on. That
terminal has only stalled (it is stopped, or the link is slow), and no frames should queue
up while it is away.
