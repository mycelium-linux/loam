
        (component
          (core module $m
            (memory (export "memory") 1)
            (data (i32.const 0) "\89PNG\r\n\1a\nvfs://x")
            (func (export "cabi_realloc") (param i32 i32 i32 i32) (result i32)
              i32.const 1024)
            (func (export "count") (result i32) i32.const 7)
            (func (export "echo") (param i32 i32) (result i32)
              i32.const 2048
              local.get 0
              i32.store
              i32.const 2052
              local.get 1
              i32.store
              i32.const 2048)
            (func (export "shot") (result i32)
              i32.const 2048
              i32.const 0
              i32.store
              i32.const 2052
              i32.const 8
              i32.store
              i32.const 2048)
            (func (export "tone") (result i32)
              i32.const 2048
              i32.const 0
              i32.store
              i32.const 2052
              i32.const 8
              i32.store
              i32.const 2048)
            (func (export "link") (result i32)
              i32.const 2048
              i32.const 8
              i32.store
              i32.const 2052
              i32.const 7
              i32.store
              i32.const 2048)
            (func (export "probe") (result i32) i32.const 0)
          )
          (core instance $i (instantiate $m))
          (alias core export $i "memory" (core memory $mem))
          (alias core export $i "cabi_realloc" (core func $realloc))
          (type $string (func (param "s" string) (result string)))
          (type $bytes (func (result (list u8))))
          (func $count (result u32)
            (canon lift (core func $i "count")))
          (func $echo (type $string)
            (canon lift (core func $i "echo") (memory $mem) (realloc $realloc) string-encoding=utf8))
          (func $shot (type $bytes)
            (canon lift (core func $i "shot") (memory $mem) (realloc $realloc)))
          (func $tone (type $bytes)
            (canon lift (core func $i "tone") (memory $mem) (realloc $realloc)))
          (func $link (result string)
            (canon lift (core func $i "link") (memory $mem) (realloc $realloc) string-encoding=utf8))
          (func $probe (result u32)
            (canon lift (core func $i "probe")))
          (instance $api
            (export "count" (func $count))
            (export "echo" (func $echo))
            (export "shot" (func $shot))
            (export "tone" (func $tone))
            (export "link" (func $link)))
          (export "test:projection/api@0.1.0" (instance $api))
          (export "probe" (func $probe))
        )
    