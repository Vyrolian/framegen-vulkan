; SPDX-License-Identifier: GPL-3.0-or-later
; Four 32-lane subgroups per 64x16 workgroup fill disjoint 160x90 grids.
; Both are below the Fast subject grid and between HUD and context.
(set-logic QF_NRA)
(declare-const gx Real)
(declare-const gy Real)
(declare-const subgroup Real)
(assert (and (<= 0 gx) (<= gx 39) (<= 0 gy) (<= gy 89)
             (<= 0 subgroup) (<= subgroup 3)))
(define-fun cell () Real (+ (* 4 gx) subgroup))
(define-fun nearX () Real (+ 128 cell))
(define-fun farX () Real (+ 288 cell))
(define-fun y () Real (+ 330 gy))
(push)
(assert (or (< nearX 80) (>= nearX 288) (< farX 288) (>= farX 448)
            (< y (+ 240 90)) (>= y 464)))
(check-sat)
(pop)

; The original colour has weight one. Each of the four model weights
; is nonnegative. The correction stays in the input colour envelope.
(declare-const c Real)
(declare-const f Real)
(declare-const s Real)
(declare-const l Real)
(declare-const r Real)
(declare-const wf Real)
(declare-const ws Real)
(declare-const wl Real)
(declare-const wr Real)
(define-fun bounded ((v Real)) Bool (and (<= 0 v) (<= v 1)))
(assert (and (bounded c) (bounded f) (bounded s) (bounded l) (bounded r)))
(assert (and (<= 0 wf) (<= 0 ws) (<= 0 wl) (<= 0 wr)))
(define-fun mass () Real (+ 1 wf ws wl wr))
(define-fun delta () Real (+ (* wf (- f c)) (* ws (- s c)) (* wl (- l c)) (* wr (- r c))))
(define-fun total () Real (+ (* c mass) delta))
(push)
(assert (or (<= mass 0) (< total 0) (> total mass)))
(check-sat)
(pop)

; Equal occlusion confidence gives zero correction. Reversing the
; source pair and exchanging its confidences selects the same colour.
(declare-const side Real)
(declare-const amount Real)
(assert (and (bounded amount) (=> (= side 0) (= amount 0))))
(define-fun reveal ((d Real) (a Real) (b Real)) Real
    (+ (* (- 1 amount) c) (* amount (ite (> d 0) b a))))
(push)
(assert (not (= (reveal side l r) (reveal (- side) r l))))
(check-sat)
(pop)

; The final gate cannot change a locked label or a clamped projection.
(declare-const lock Real)
(declare-const inside Real)
(declare-const travel Real)
(declare-const veto Real)
(assert (and (bounded lock) (bounded inside) (bounded travel) (bounded veto)))
(define-fun gate () Real (* travel (- 1 veto) inside (- 1 lock)))
(assert (or (not (bounded gate)) (and (or (= lock 1) (= inside 0)) (not (= gate 0)))))
(check-sat)
