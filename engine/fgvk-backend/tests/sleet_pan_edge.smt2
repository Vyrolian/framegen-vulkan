; SPDX-License-Identifier: GPL-3.0-or-later
; Projecting farther than the true displacement lets the border test
; choose a single source. Each axis of the true projection must remain
; in bounds if that extended projection is inside.
(set-logic QF_NRA)
(declare-const p Real)
(declare-const displacement Real)
(declare-const size Real)
(declare-const reach Real)
(assert (and (> size 0) (<= 0 p) (<= p size) (<= 1 reach) (<= reach 2.83)))
(define-fun extended () Real (+ p (* reach displacement)))
(define-fun actual () Real (+ p displacement))
(push)
(assert (and (< 0 extended) (< extended size)))
(assert (or (<= actual 0) (>= actual size)))
(check-sat)
(pop)
; The signed border is the difference of the two interior scores.
; All remaining confidence factors are in [0,1].
(declare-const left Real)
(declare-const right Real)
(declare-const confidence Real)
(assert (and (<= 0 left) (<= left 1) (<= 0 right) (<= right 1)
             (<= 0 confidence) (<= confidence 1)))
(define-fun useRight ((l Real) (r Real)) Bool (>= r l))
(define-fun border () Real (- right left))
(assert (> (* confidence (ite (< border 0) (- border) border)) 0.5))
(push)
(assert (<= (ite (useRight left right) right left) 0.5))
(check-sat)
(pop)
; Swapping the input images must select the opposite source index.
(push)
(assert (= (useRight left right) (useRight right left)))
(check-sat)
(pop)
