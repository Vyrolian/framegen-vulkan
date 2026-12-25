# Worked examples

These tables come from the renderer's own code. The test `policy/tests/examples.rs` calculates them again and fails if they differ, so they can be used to check another implementation. All times are nanoseconds.

## Source cap

One clock, in order. The rate changes twice, once with and once without its phase. See [the rule](rate.md#source-cap).

| Now | Cap | Change | Returns at | Late |
| --- | --- | --- | --- | --- |
| 1 000 000 000 | 60 | Restart | 1 000 000 000 | 0 |
| 1 005 000 000 | 60 | Restart | 1 016 666 666 | 0 |
| 1 040 000 000 | 60 | Restart | 1 040 000 000 | 6 666 668 |
| 1 045 000 000 | 59 | PreservePhase | 1 056 949 151 | 0 |
| 1 075 000 000 | 120 | Restart | 1 075 000 000 | 0 |
| 1 076 000 000 | 0 | Restart | 1 076 000 000 | 0 |

## Effective cap

Each row is a new `AutoCap` with active generation. See [the rule](rate.md#the-effective-cap).

| User cap | Refresh | Outputs per source | Target | Cap | Automatic |
| --- | --- | --- | --- | --- | --- |
| 0 | 239.96 | 2 | none | 119.9800 | yes |
| 90 | 239.96 | 2 | none | 90.0000 | no |
| 144 | 239.96 | 2 | none | 119.9800 | yes |
| 0 | 143.9 | 2 | 180 | 71.9500 | yes |
| 0 | 239.96 | 2 | 180 | 90.0000 | yes |
| 0 | 239.96 | 1 | none | 0.0000 | no |
| 0 | unknown | 3 | none | 0.0000 | no |
| 0 | unknown | 3 | 120 | 40.0000 | yes |

## Lowest multiplier for a target

A target of 180. The game takes the same time for every frame, first 16 ms, from frame 200 on 10 ms. The table has a row for each change. See [the rule](rate.md#lowest-multiplier-for-a-target).

| Frame | Time | Multiplier |
| --- | --- | --- |
| 0 | 17 000 000 | 2 |
| 96 | 1 553 000 000 | 3 |
| 544 | 6 651 000 000 | 2 |

## Whole multiples

A target of 200, a multiplier of 2 and room for 4 generated outputs. The first row is the first source. See [the rule](rate.md#whole-multiples).

| Interval | Samples | Real | Step | Early | Restart |
| --- | --- | --- | --- | --- | --- |
| 1 000 000 | none | yes | 5 000 000 | 0 | yes |
| 10 000 000 | 0.500000 | yes | 5 000 000 | 0 | no |
| 10 000 000 | 0.500000 | yes | 5 000 000 | 0 | no |
| 13 000 000 | 0.333333, 0.666667 | yes | 5 000 000 | 2 500 000 | no |
| 13 000 000 | 0.500000 | yes | 5 000 000 | 4 500 000 | no |
| 13 000 000 | 0.333333, 0.666667 | yes | 5 000 000 | 1 500 000 | no |
| 10 000 000 | 0.500000 | yes | 5 000 000 | 3 500 000 | no |
| 7 000 000 | none | yes | 5 000 000 | 3 500 000 | no |
| 300 000 000 | none | yes | 5 000 000 | 0 | yes |
| 10 000 000 | 0.500000 | yes | 5 000 000 | 0 | no |

## Even grid with exact times

A target of 200 for a game whose frames start on the beat or beside it. See [the rule](rate.md#even-grid).

| Interval | Samples | Real | Step | Early | Restart |
| --- | --- | --- | --- | --- | --- |
| 1 000 000 | none | yes | 5 000 000 | 0 | yes |
| 10 000 000 | 0.500000 | yes | 5 000 000 | 5 000 000 | no |
| 10 000 000 | 0.500000 | yes | 5 000 000 | 5 000 000 | no |
| 15 000 000 | 0.333333, 0.666667 | yes | 5 000 000 | 5 000 000 | no |
| 10 000 000 | 0.500000 | yes | 5 000 000 | 5 000 000 | no |
| 12 000 000 | 0.416667, 0.833333 | no | 5 000 000 | 5 000 000 | no |
| 13 000 000 | 0.230769, 0.615385 | yes | 5 000 000 | 3 000 000 | no |
| 10 000 000 | 0.500000 | yes | 5 000 000 | 5 000 000 | no |
| 5 000 000 | none | yes | 5 000 000 | 5 000 000 | no |
| 40 000 000 | 0.200000, 0.400000, 0.600000, 0.800000 | yes | 5 000 000 | 0 | no |

## The beat

Beats every 5 ms from an origin of 1 002 ms, frames at least two beats apart. See [the rule](rate.md#the-beat).

| Now | Start |
| --- | --- |
| 1 100 000 000 | 1 102 000 000 |
| 1 103 000 000 | 1 112 000 000 |
| 1 112 200 000 | 1 122 000 000 |
| 1 125 000 000 | 1 132 000 000 |
| 1 500 000 000 | 1 502 000 000 |

## Output times of a fixed multiplier

A multiplier of 2 and a cap of 100. Every batch is finished 1 ms after its present. These are the times before the [slots](output.md#slots). See [the rule](rate.md#output-times-of-a-fixed-multiplier).

| Arrival | Deadline | Method | Usual gap | Output times |
| --- | --- | --- | --- | --- |
| 1 000 000 000 | 1 000 000 000 | spread | unknown | 1 001 000 000, 1 006 000 000 |
| 1 008 000 000 | 1 010 000 000 | inside the cap | 8 000 000 | 1 009 000 000, 1 014 000 000 |
| 1 016 000 000 | 1 020 000 000 | inside the cap | 8 000 000 | 1 019 000 000, 1 024 000 000 |
| 1 024 000 000 | 1 030 000 000 | inside the cap | 8 000 000 | 1 029 000 000, 1 034 000 000 |
| 1 052 000 000 | 1 052 000 000 | spread | 8 000 000 | 1 053 000 000, 1 058 000 000 |
| 1 064 000 000 | 1 064 000 000 | spread | 9 333 333 | 1 065 000 000, 1 070 000 000 |
| 1 076 000 000 | 1 076 000 000 | spread | 10 666 666 | 1 077 000 000, 1 082 333 333 |
| 1 088 000 000 | 1 088 000 000 | spread | 12 000 000 | 1 089 000 000, 1 095 000 000 |
| 1 100 000 000 | 1 100 000 000 | spread | 12 000 000 | 1 101 000 000, 1 107 000 000 |
| 1 112 000 000 | 1 112 000 000 | spread | 12 000 000 | 1 113 000 000, 1 119 000 000 |
| 1 124 000 000 | 1 124 000 000 | spread | 12 000 000 | 1 125 000 000, 1 131 000 000 |
| 1 136 000 000 | 1 136 000 000 | spread | 12 000 000 | 1 137 000 000, 1 143 000 000 |
| 1 148 000 000 | 1 148 000 000 | spread | 12 000 000 | 1 149 000 000, 1 155 000 000 |

## Display times

A display with 4 ms between refreshes, one of them at 1 000 ms, and two outputs per source that is usually 16 ms long. See [the rule](output.md#planning-a-batch).

| Real output due | Refreshes | Display times |
| --- | --- | --- |
| 1 021 000 000 | 1 016 000 000, 1 024 000 000 | 1 014 000 000, 1 022 000 000 |
| 1 036 000 000 | 1 032 000 000, 1 040 000 000 | 1 030 000 000, 1 038 000 000 |
| 1 055 000 000 | 1 048 000 000, 1 056 000 000 | 1 046 000 000, 1 054 000 000 |
| 1 064 000 000 | 1 064 000 000, 1 068 000 000 | 1 062 000 000, 1 066 000 000 |
| 1 095 000 000 | 1 088 000 000, 1 096 000 000 | 1 086 000 000, 1 094 000 000 |

## Release controller

An interval of 10 ms. The lead is the time from the arrival to the deadline. See [the rule](waits.md#release-controller).

| Lead | Delay | Margin |
| --- | --- | --- |
| 9 000 000 | 1 000 000 | 1 000 000 |
| 9 000 000 | 2 000 000 | 1 000 000 |
| 8 000 000 | 2 851 562 | 1 187 500 |
| 5 000 000 | 3 259 277 | 1 738 279 |
| 3 000 000 | 3 375 885 | 2 067 136 |
| 1 000 000 | 3 203 955 | 2 375 440 |
| -60 000 000 | 0 | 4 164 475 |
| 2 000 000 | 0 | 5 841 694 |

## Recovery

Every source asks for two generated outputs. The first one is refused, and so is the first probe that has an output. See [the rule](lifetime.md#recovery).

| Now | Samples | Result |
| --- | --- | --- |
| 0 | 0.333333, 0.666667 | refused |
| 100 000 000 | none | not called |
| 250 000 000 | none | history |
| 260 000 000 | none | history |
| 270 000 000 | none | history |
| 280 000 000 | 0.500000 | refused |
| 500 000 000 | none | not called |
| 780 000 000 | none | history |
| 790 000 000 | none | history |
| 800 000 000 | none | history |
| 810 000 000 | 0.500000 | delivered |
| 820 000 000 | 0.333333, 0.666667 | delivered |
