; SPDX-License-Identifier: GPL-3.0-or-later
; Local real-arithmetic model of resolveMotion and the anchor blend.
; Treat the affine score as arbitrary, including all possible weights.
(set-logic QF_NRA)
(declare-const t Real)
(declare-const score Real)
(declare-const inside Bool)
(declare-const anchor Real)
(declare-const error Real)
(declare-const otherError Real)
(declare-const difference Real)
(define-fun unit ((x Real)) Bool (and (<= 0 x) (<= x 1)))
(define-fun clamp ((x Real)) Real (ite (< x 0) 0 (ite (> x 1) 1 x)))
(define-fun gain () Real (ite (> error otherError) (- error otherError) 0))
(define-fun weight () Real
  (ite (> difference 0)
       (ite (<= (* difference (clamp score)) gain) (clamp score) (/ gain difference))
       0))
(define-fun share ((time Real)) Real
  (ite inside (* 2 time 2 (- 1 time) weight) 0))
(define-fun w () Real (share t))
(define-fun primary () Real (* (- 1 anchor) (- 1 w)))
(define-fun alternate () Real (* (- 1 anchor) w))

; Reversal holds for the same evidence. This does not model the grid fit.
(assert (and (unit t) (unit anchor) (unit error) (unit otherError) (unit difference)))
(assert (not (and (unit w)
                  (= w (share (- 1 t)))
                  (= (share 0) (share 1) 0)
                  (=> inside (= (share 0.5) weight))
                  (<= (* w difference) gain)
                  (=> (<= error otherError) (= w 0))
                  (=> (or (not inside) (<= score 0)) (= w 0))
                  (unit primary) (unit alternate)
                  (= (+ primary alternate anchor) 1)
                  (=> (= anchor 1) (= primary alternate 0)))))
(check-sat)
