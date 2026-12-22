; SPDX-License-Identifier: GPL-3.0-or-later
; Real-arithmetic model of borderVisibility in synth_forward_guide.comp.
; t is the weight of the last source. Check all four projection states.
(set-logic QF_LRA)
(define-fun visibility ((t Real) (left Bool) (right Bool)) Real
  (ite left (ite right (+ (* 0.25 t) 0.375) (+ (* 0.5 t) 0.5))
            (ite right (* 0.5 t) t)))

; Applying the two original border adjustments in either order must
; give the same answer when at most one projection is missing.
(define-fun first-adjustment ((t Real) (outside Bool)) Real
  (ite outside (/ (+ t 1) 2) t))
(define-fun last-adjustment ((t Real) (outside Bool)) Real
  (ite outside (/ t 2) t))
(declare-const t Real)
(declare-const left Bool)
(declare-const right Bool)
(define-fun w () Real (visibility t left right))
(define-fun lr () Real (last-adjustment (first-adjustment t left) right))
(define-fun rl () Real (first-adjustment (last-adjustment t right) left))

; A counterexample violates at least one of the following properties.
(assert (and (<= 0 t) (<= t 1)))
(assert (not (and (<= 0 w) (<= w 1)
                  (= (+ w (visibility (- 1 t) right left)) 1)
                  (=> (not (and left right)) (= w lr rl))
                  (= w (/ (+ lr rl) 2)))))
(check-sat)
