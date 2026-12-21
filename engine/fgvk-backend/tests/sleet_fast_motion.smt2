; SPDX-License-Identifier: GPL-3.0-or-later
; Real-arithmetic bounds for fast_motion.glsl. Distance is the mean RGB
; distance between the fitted colour and the stationary pair. Gain is
; the nonnegative improvement in source agreement.
(set-logic QF_NRA)
(declare-const distance Real)
(declare-const gain Real)
(declare-const time Real)
(declare-const ink Real)
(assert (and (>= distance 0) (>= gain 0) (<= 0 time) (<= time 1)
             (<= 0 ink) (<= ink 1)))
(define-fun denom () Real (ite (> distance 0.0001) distance 0.0001))
(define-fun hold () Real (ite (> gain (* 0.65 denom)) 0.65 (/ gain denom)))
(define-fun phase () Real (* 4 time (- 1 time)))
(define-fun weight () Real (* phase (ite (> ink hold) ink hold)))
; Without ink evidence the correction is bounded by the improvement
; and at least 35 percent of the moving colour survives.
(push)
(assert (= ink 0))
(assert (or (> (* weight distance) gain) (> weight 0.65)))
(check-sat)
(pop)
; Bright strokes may exceed that limit but cannot extrapolate.
(push)
(assert (or (< weight 0) (> weight 1)))
(check-sat)
(pop)
(push)
(assert (or (= time 0) (= time 1)))
(assert (not (= weight 0)))
(check-sat)
(pop)
(push)
(assert (= time 0.5))
(assert (= ink 1))
(assert (not (= weight 1)))
(check-sat)
(pop)
