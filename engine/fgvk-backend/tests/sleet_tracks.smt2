; SPDX-License-Identifier: GPL-3.0-or-later
; half_midpoint packs two kinds of endpoint measurement in zw.
; Check that an accepted short track cannot enter the long-track
; range used by full_fit. The units here are half-resolution texels.
(set-logic QF_NRA)
(declare-const vx Real)
(declare-const vy Real)
(declare-const sx Real)
(declare-const sy Real)
(declare-const x Real)
(declare-const y Real)
(declare-const found Bool)
(define-fun sq ((v Real)) Real (* v v))
(define-fun norm2 ((a Real) (b Real)) Real (+ (sq a) (sq b)))
(define-fun rapid () Bool (> (norm2 vx vy) (sq 18)))
; v includes the endpoint sign. seed = round(2v).
(assert (<= (- 0.5) (- sx (* 2 vx)) 0.5))
(assert (<= (- 0.5) (- sy (* 2 vy)) 0.5))
; A successful trial starts within +/-24 on both axes, followed by
; steps of 4, 2 and 1. A miss starts at the seed.
(assert (ite found (and (<= (- 31) x 31) (<= (- 31) y 31))
                   (and (<= (- 7) (- x sx) 7) (<= (- 7) (- y sy) 7))))
(assert (>= (norm2 (- x sx) (- y sy)) (sq 9)))
(define-fun collision () Bool (> (norm2 (* 0.5 x) (* 0.5 y)) (sq 24)))
; With the rapid-seed guard, every accepted short result fits.
(push)
(assert (or (not rapid) found))
(assert collision)
(check-sat)
(pop)
; Removing the guard makes the collision reachable. Check a witness
; that also passes the minimum displacement test.
(assert (and (not found) (= vx 25) (= vy 0) (= x 57) (= y 7)))
(assert collision)
(set-info :status sat)
(check-sat)
