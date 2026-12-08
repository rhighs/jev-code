type Seg = [text: string, cls?: string];

export type StepKind = 'header' | 'prompt' | 'meta' | 'decision' | 'card' | 'approval' | 'output' | 'summary';

export interface SessionLine {
  kind: StepKind;
  segments: Seg[];
}

const decision = (key: string, value: string): SessionLine => ({
  kind: 'decision',
  segments: [
    [`  ${key}`, 't-key'],
    [' → ', 't-arrow'],
    [value, 't-val'],
  ],
});

export const session: SessionLine[] = [
  { kind: 'header', segments: [['Jev Code · jev-latest', 't-mute']] },
  { kind: 'header', segments: [['Permissions: ask · /help · /exit', 't-mute']] },
  { kind: 'prompt', segments: [['› write hello.py that prints Hello, world! and then run it with python3', 't-prompt']] },
  { kind: 'meta', segments: [['── turn 1 · 0 files', 't-mute']] },
  decision('unit_count', '0'),
  decision('module_body', 'expr'),
  decision('expression', 'call'),
  decision('callee', 'name_0'),
  decision('argument_count', '1'),
  decision('argument_0', 'string'),
  decision('string', 'value_58'),
  decision('module_body', 'finish'),
  { kind: 'card', segments: [['✓ write_file hello.py · 17 ms · 9 req', 't-ok']] },
  { kind: 'output', segments: [['  │   1  ', 't-mute'], ["print('Hello, world!')", 't-code']] },
  { kind: 'meta', segments: [['── turn 2 · 1 file', 't-mute']] },
  decision('plan', 'plan_0'),
  {
    kind: 'approval',
    segments: [
      ['? Allow ', 't-warn'],
      ["bash 'python3' 'hello.py'", 't-val'],
      ['?  ', 't-warn'],
      ['y allow · n deny · a always', 't-mute'],
    ],
  },
  { kind: 'card', segments: [["✓ bash 'python3' 'hello.py' · exit 0 · 34 ms · 3 req", 't-ok']] },
  { kind: 'output', segments: [['  │ ', 't-mute'], ['Hello, world!']] },
  { kind: 'meta', segments: [['── turn 3 · 1 file', 't-mute']] },
  { kind: 'card', segments: [['[completed]', 't-ok']] },
  { kind: 'summary', segments: [['  Wrote hello.py.']] },
  { kind: 'summary', segments: [['  Bash exited with code 0.']] },
  {
    kind: 'summary',
    segments: [
      ['7.1 s · 3/50 turns · 16/512 requests · 23073 tokens · run e434ea67-d441-4488-b53f-f3af427b4d82', 't-mute'],
    ],
  },
];
