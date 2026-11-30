<?php

/**
 * A worker that writes a line per WebSocket event to the file named by VOLUCER_EVENT_LOG.
 *
 * A file rather than stdout, because stdout is the protocol: the Rust test reads this journal after
 * the connection has closed and asserts on what the application actually saw. Printing would put
 * the events in the response body instead, i.e. in the frames.
 *
 * Each line is `<event> <connection id> <payload>`, so a test can tell an `open` for one connection
 * from a `close` for another, and can tell which event produced which frame.
 */

// The SDK is a checkout of its own, either named by the test or found beside this repository. The
// Rust side has the same rule in `volucer_testkit::sdk_dir`, and one env var for both means a test
// that finds the SDK and a worker that loads it cannot disagree about which one.
//
// **The checked-in `autoload.php`, not `vendor/autoload.php`.** The SDK ships its own PSR-4 loader
// so that `php example/worker.php` works on a fresh clone with no `composer install`, and CI never
// runs one: the checkout step fetches the repository, which has no `vendor/` at all. A fixture that
// required the composer file was therefore a hard failure in CI and a pass only on a machine that
// had happened to install dependencies.
$sdk = getenv('VOLUCER_SDK_DIR');
if ($sdk === false || $sdk === '') {
    $sdk = __DIR__ . '/../../../../../volucer-php-sdk';
}
require rtrim($sdk, '/\\') . '/autoload.php';

$log = getenv('VOLUCER_EVENT_LOG');
if ($log === false || $log === '') {
    fwrite(STDERR, "VOLUCER_EVENT_LOG is not set\n");
    exit(1);
}

$worker = new \Volucer\Worker(STDIN, STDOUT, STDERR);

// `serveWebSocket` registers the handler and installs the loop. Its default HTTP answer is a 404,
// which is right: this backend's only route is the endpoint.
$worker->serveWebSocket(static function (\Volucer\WebSocket $socket, \Volucer\Worker $worker) use ($log): ?string {
    file_put_contents(
        $log,
        sprintf("%s %d %s\n", $socket->event, $socket->connection, $socket->payload),
        FILE_APPEND | LOCK_EX,
    );

    // The `open` answers with a greeting, which is the one event whose reply a client observes as a
    // frame immediately after the handshake. A `message` is echoed. A `close` is never answered — the
    // SDK drops the reply for it — so `null` there is the honest value.
    return match ($socket->event) {
        \Volucer\WebSocket::OPEN => "hello {$socket->connection}",
        \Volucer\WebSocket::MESSAGE => "echo: {$socket->payload}",
        \Volucer\WebSocket::CLOSE => null,
    };
});
