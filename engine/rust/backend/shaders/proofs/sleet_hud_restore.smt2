; SPDX-License-Identifier: GPL-3.0-or-later
; One channel of hud_restore.comp before rounding to RGBA8.
(set-logic QF_NRA)
(declare-const t Real)
(declare-const a Real)
(declare-const b Real)
(declare-const x Real)
(declare-const y Real)
(declare-const bg Real)
(declare-const alpha Real)
(declare-const ink Real)
(define-fun blend ((u Real) (v Real)) Real (+ (* (- 1 t) u) (* t v)))
(define-fun restore ((u Real) (v Real) (opacity Real)) Real
    (+ (blend u v) (* (- 1 opacity) (- bg (blend x y)))))
(define-fun over ((color Real)) Real (+ (* alpha ink) (* (- 1 alpha) color)))
; A hard cut selects one original even if a previously confirmed tile
; has nonzero opacity. A tie keeps the first unless the last is revealed.
(declare-const reveal Bool)
(define-fun cut () Real (ite (or reveal (> t (/ 1 2))) b a))
(push)
(assert (or (and reveal (distinct cut b))
            (and (not reveal) (<= t (/ 1 2)) (distinct cut a))
            (and (> t (/ 1 2)) (distinct cut b))))
(check-sat)
(pop)
; Unsupported pixel, unmodified endpoints.
(push)
(assert (distinct (restore x y 0) bg))
(check-sat)
(pop)
; Opaque pixel, arbitrary inferred backgrounds.
(push)
(assert (distinct (restore a b 1) (blend a b)))
(check-sat)
(pop)
; Static translucent ink over two correctly recovered backgrounds.
(push)
(assert (distinct (restore (over x) (over y) alpha) (over bg)))
(check-sat)
(pop)
; The subtracted background and the synthesis must use the same time.
(push)
(assert (= bg (blend x y)))
(assert (distinct (restore a b alpha) (blend a b)))
(check-sat)
(pop)
