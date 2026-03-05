run:
	wasm-pack build --target web --out-dir pkg
	(sleep 1; open http://127.0.0.1:8080)&
	http-server .
