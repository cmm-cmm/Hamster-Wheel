<?php
// Times one Laravel request through Octane's Worker, and through the bare
// kernel on the booted base application, to see what Octane's isolation costs.
$appPath = $argv[1]; $path = $argv[2] ?? '/login'; $n = (int)($argv[3] ?? 2000);
require $appPath . '/vendor/autoload.php';
use Laravel\Octane\{ApplicationFactory, RequestContext, Worker, OctaneResponse};
use Laravel\Octane\Contracts\Client;
use Illuminate\Http\Request;
final class NullClient implements Client {
    public int $bytes = 0;
    public function marshalRequest(RequestContext $context): array { return [$context->request, $context]; }
    public function respond(RequestContext $context, OctaneResponse $response): void {
        $this->bytes += strlen((string) $response->response->getContent());
    }
    public function error(Throwable $e, \Illuminate\Foundation\Application $app, Request $request, RequestContext $context): void { fwrite(STDERR, $e->getMessage()."\n"); }
}
$client = new NullClient();
$worker = new Worker(new ApplicationFactory($appPath), $client);
$worker->boot();
$make = fn () => Request::create($path, 'GET', [], [], [], ['HTTP_HOST' => 'localhost', 'REMOTE_ADDR' => '127.0.0.1']);
for ($i = 0; $i < 300; $i++) { $worker->handle($make(), new RequestContext([])); }
$t = hrtime(true); $c0 = getrusage();
for ($i = 0; $i < $n; $i++) { $worker->handle($make(), new RequestContext([])); }
$octane = (hrtime(true) - $t) / $n / 1000;
$bare = 0;
$t = hrtime(true);
for ($i = 0; $i < $n; $i++) { $r = $make(); }
$build = (hrtime(true) - $t) / $n / 1000;
printf("path=%s octane_handle=%.0f us bare_kernel=%.0f us request_create=%.1f us bytes=%d php=%s jit=%s\n", $path, $octane, $bare, $build, $client->bytes, PHP_VERSION, ini_get('opcache.jit'));
