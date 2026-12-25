; SPDX-License-Identifier: GPL-3.0-or-later
; Real-arithmetic model of the dark core override on camera sweeps.
; Movement includes projection agreement. Represent smoothstep by
; its closed range and exact plateaus.
(set-logic QF_NRA)
(define-fun unit ((x Real)) Bool (and (<= 0 x) (<= x 1)))
(declare-const keep Real)
(declare-const moving Real)
(declare-const clipped Bool)
(declare-const rise Real)
(declare-const fall Real)
(declare-const crossing Real)
(assert (and (unit keep) (unit moving) (unit rise) (unit fall) (unit crossing)))
(assert (=> (or (<= rise 0.04) (<= fall 0.04)) (= crossing 0)))
(assert (=> (and (>= rise 0.18) (>= fall 0.18)) (= crossing 1)))
(define-fun result () Real
    (ite (and (> keep 0) (> moving 0) (not clipped))
        (* keep (- 1 (* moving crossing))) keep))
(assert (not (and
    (<= 0 result keep)
    (=> (or clipped (= moving 0) (<= rise 0.04) (<= fall 0.04)) (= result keep))
    (=> (and (not clipped) (= moving 1) (>= rise 0.18) (>= fall 0.18)) (= result 0)))))
(check-sat)
