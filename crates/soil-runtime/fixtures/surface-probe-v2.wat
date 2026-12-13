;; Host-owned 128x128 RGBA probe. The guest is a real soil:surface consumer:
;; it asks the host for extent/scale/delivery, presents its own pixels, and
;; polls the host's ordered normalized key stream. version: orange.
(module
 (import "soil:surface/surface@0.1.0" "present-rgba" (func $present (param i32 i32 i32 i32) (result i32)))
 (import "soil:surface/surface@0.1.0" "size" (func $size (result i64)))
 (import "soil:surface/surface@0.1.0" "scale" (func $scale (result f64)))
 (import "soil:surface/surface@0.1.0" "delivery" (func $delivery (result i32)))
 (import "soil:surface/input@0.1.0" "interactive" (func $interactive (result i32)))
 (import "soil:surface/input@0.1.0" "poll" (func $poll (param i32) (result i32)))
 (memory (export "memory") 2)
 (global $last_key (export "last_key") (mut i32) (i32.const 0))
 (global $frames (export "frames") (mut i32) (i32.const 0))
 (func $fill (param $r i32) (param $g i32) (param $b i32)
  (local $ptr i32) (local $end i32)
  (local.set $ptr (i32.const 0))
  (local.set $end (i32.const 65536))
  (block $done
   (loop $next
    (br_if $done (i32.ge_u (local.get $ptr) (local.get $end)))
    (i32.store8 (local.get $ptr) (local.get $r))
    (i32.store8 (i32.add (local.get $ptr) (i32.const 1)) (local.get $g))
    (i32.store8 (i32.add (local.get $ptr) (i32.const 2)) (local.get $b))
    (i32.store8 (i32.add (local.get $ptr) (i32.const 3)) (i32.const 255))
    (local.set $ptr (i32.add (local.get $ptr) (i32.const 4)))
    (br $next))))
 (func (export "run") (result i32)
  (local $key i32)
  (block $none
   (loop $drain
    (local.set $key (call $poll (i32.const 0)))
    (br_if $none (i32.eqz (local.get $key)))
    (global.set $last_key (local.get $key))
    (br $drain)))
  ;; v1 identity: blue. A received key raises the green channel.
  (call $fill
   (i32.const 180)
   (i32.add (i32.const 64) (i32.mul (global.get $last_key) (i32.const 24)))
   (i32.const 24))
  (drop (call $present (i32.const 0) (i32.const 65536) (i32.const 128) (i32.const 128)))
  (global.set $frames (i32.add (global.get $frames) (i32.const 1)))
  (i32.const 0)))
