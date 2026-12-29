; SPDX-License-Identifier: GPL-3.0-or-later
; One axis of a valid pixel. The two axes are independent.
; hud_restore uses 16 invocations per group and two pixels per invocation.
(set-logic QF_LIA)
(declare-const size Int)
(declare-const p Int)
(assert (and (<= 0 p) (< p size)))
(define-fun invocation () Int (div p 2))
(define-fun corner () Int (mod p 2))
(define-fun group () Int (div invocation 16))
(define-fun groups () Int (div (+ size 31) 32))
; The covering invocation exists, even on an odd final column or row.
(push)
(assert (or (< group 0) (>= group groups)
            (distinct p (+ (* 2 invocation) corner))))
(check-sat)
(pop)
; No other invocation or corner can own this pixel.
(declare-const other Int)
(declare-const k Int)
(push)
(assert (and (<= 0 k) (< k 2) (= p (+ (* 2 other) k))))
(assert (or (distinct other invocation) (distinct k corner)))
(check-sat)
(pop)
; Synthesis indexes by output pixel, restoration by workgroup.
; Both use bit 2 of the same unchanged flag word.
(assert (distinct (div p 32) group))
(check-sat)
