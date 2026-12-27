# Deploy report

All **3** services are up after `v2.4`.

## Changes

```diff
@@ -1,3 +1,3 @@
 fn main() {
-    println!("old <a>");
+    println!("new & better");
 }
```

```console
$ cargo test
test result: ok. 3 passed
```

```shell-session
$ echo "<hi>"
<hi>
```

```rust
let x = 1;
```
