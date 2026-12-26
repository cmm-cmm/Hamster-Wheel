<?php

declare(strict_types=1);

/**
 * One Laravel request through Octane's own steps, without the machinery
 * between them.
 *
 * Laravel\Octane\Worker::handle() prepares a request by dispatching
 * RequestReceived to about forty listeners, each of which asks the container
 * whether its service is in use and then for the service. Afterwards the HTTP
 * kernel builds every middleware a second time only to ask whether it has a
 * terminate() method. For a small page that was a third of the worker's time.
 * HamsterOctaneCycle does the same work in the same order in one place:
 * services are read from the container once, a listener whose service was
 * never resolved is not called, and a middleware without terminate() is not
 * built again (Laravel 13.49 skips it too).
 *
 * This is a copy of what Octane does, so it is used only where it provably is
 * one: each method it stands in for must have exactly the code that was
 * reviewed (HAMSTER_CYCLE_REVIEWED). Another version, a replaced listener or a
 * customized kernel falls back to Octane's own code, whole or for that step.
 * What an application may change at run time (listeners, wildcard listeners, a
 * faked dispatcher, container hooks) is checked on every request.
 *
 * Between requests, prepareNext() already does the part no request has a say
 * in, so that a worker spends its wait on it and not the next client.
 *
 * HAMSTER_LARAVEL_FAST_CYCLE=0 always uses Octane's own Worker::handle(); with
 * =1 a worker that has to use it says why on standard error.
 */

use Illuminate\Contracts\Events\Dispatcher as DispatcherContract;
use Illuminate\Contracts\Http\Kernel as KernelContract;
use Illuminate\Events\Dispatcher;
use Illuminate\Foundation\Application;
use Illuminate\Foundation\Events\Terminating;
use Illuminate\Foundation\Http\Kernel;
use Illuminate\Http\Request;
use Illuminate\Routing\Route;
use Illuminate\Routing\RouteCollection;
use Illuminate\Routing\Router;
use Laravel\Octane\Contracts\Client;
use Laravel\Octane\Contracts\ServesStaticFiles;
use Laravel\Octane\CurrentApplication;
use Laravel\Octane\Events\RequestHandled;
use Laravel\Octane\Events\RequestReceived;
use Laravel\Octane\Events\RequestTerminated;
use Laravel\Octane\Listeners;
use Laravel\Octane\OctaneResponse;
use Laravel\Octane\RequestContext;
use Laravel\Octane\Worker;

require_once __DIR__ . '/laravel_cycle_reviewed.php';

/**
 * A digest of a method's code: its tokens without comments and with every
 * run of white space as one space. Null when the source cannot be read.
 */
function hamster_method_digest(string $class, string $method): ?string
{
    static $files = [];
    if (! method_exists($class, $method)) {
        return null;
    }
    $reflection = new ReflectionMethod($class, $method);
    $file = $reflection->getFileName();
    if ($file === false) {
        return null;
    }
    $lines = $files[$file] ??= @file($file);
    if (! is_array($lines)) {
        return null;
    }
    $start = (int) $reflection->getStartLine();
    $source = implode('', array_slice($lines, $start - 1, (int) $reflection->getEndLine() - $start + 1));

    return hamster_code_digest($source);
}

function hamster_code_digest(string $source): string
{
    $code = '';
    foreach (token_get_all('<?php ' . $source) as $token) {
        if (! is_array($token)) {
            $code .= $token;
        } elseif ($token[0] === T_WHITESPACE) {
            $code .= ' ';
        } elseif ($token[0] !== T_COMMENT && $token[0] !== T_DOC_COMMENT && $token[0] !== T_OPEN_TAG) {
            $code .= $token[1];
        }
    }

    return substr(hash('sha256', trim((string) preg_replace('/\s+/', ' ', $code))), 0, 16);
}

/** The worker's request cycle, or null to use Octane's own Worker::handle(). */
function hamster_octane_cycle(Worker $worker, Client $client): ?HamsterOctaneCycle
{
    $setting = getenv('HAMSTER_LARAVEL_FAST_CYCLE');
    if ($setting === '0') {
        return null;
    }
    $cycle = HamsterOctaneCycle::create($worker, $client, $reason);
    if ($cycle === null && $setting === '1') {
        fwrite(STDERR, "laravel worker: requests use Octane's own cycle: {$reason}\n");
    }

    return $cycle;
}

final class HamsterOctaneCycle
{
    private Application $app;
    /** What the worker holds between requests; null in Octane before 2.24, which kept the last request. */
    private ?Request $bootRequest;
    private Dispatcher $events;
    /** @var array<class-string, object> Octane's own listeners, for the steps left to them. */
    private array $listeners = [];
    /** Listeners the application added after Octane's defaults. */
    private array $extraListeners;
    /** @var array<string, list<array|null>> event name => its listeners as reviewed at boot */
    private array $reviewed = [];
    /** @var array<string, list<string>> event name => the names its listeners register under */
    private array $names = [];
    /** RequestTerminated's listeners when all can be called as they are, else null. */
    private ?array $afterRequest;
    /** Whether Kernel::terminate() may be done here for the booted kernel. */
    private bool $terminatesKernel;
    /** @var array<string, class-string> middleware as configured => its class, which has no terminate() */
    private array $endless = [];
    /** @var array<string, array{0: array, 1: array}> a route's middleware names => the router's rules and answer */
    private array $gathered = [];
    /** Whether an Octane instance made for one request can have routes. */
    private bool $mayHaveRoutes;
    /** Carbon's service provider, which FlushLocaleState points at each sandbox. */
    private ?object $carbon = null;
    /** Stands in for the request in prepareNext(). */
    private ?Request $noRequest = null;
    /** @var array{0: Application, 1: RequestReceived, 2: object}|null the next request's sandbox, from prepareNext() */
    private ?array $next = null;

    private Closure $container;
    private Closure $bindings;
    private Closure $quiet;
    private Closure $middleware;
    private Closure $finishKernel;
    private Closure $forgetRoute;
    private Closure $handledCallbacks;
    private Closure $workerError;

    /**
     * The cycle for a booted worker, or null with $reason when this
     * application has to go through Octane's own Worker::handle().
     */
    public static function create(Worker $worker, Client $client, ?string &$reason = null): ?self
    {
        $app = $worker->application();
        if ($client instanceof ServesStaticFiles) {
            $reason = 'the client serves static files';
            return null;
        }
        foreach (HAMSTER_CYCLE_REVIEWED as $method => $digests) {
            [$class, $name] = explode('::', $method);
            if (! in_array(hamster_method_digest($class, $name), $digests, true)) {
                $reason = "{$method}() is not a version this worker knows";
                return null;
            }
        }
        $events = $app->bound('events') ? $app->make('events') : null;
        if ($events === null || get_class($events) !== Dispatcher::class
            || $app->make(DispatcherContract::class) !== $events) {
            $reason = 'the application replaces the event dispatcher';
            return null;
        }
        $defaults = array_values([
            ...Laravel\Octane\Octane::prepareApplicationForNextOperation(),
            ...Laravel\Octane\Octane::prepareApplicationForNextRequest(),
        ]);
        if ($defaults !== HAMSTER_CYCLE_LISTENERS) {
            $reason = "Octane's default RequestReceived listeners are not the ones this worker knows";
            return null;
        }
        $registered = $events->getRawListeners()[RequestReceived::class] ?? [];
        foreach ($defaults as $index => $class) {
            $listener = $registered[$index] ?? null;
            // hamster_resolve_octane_listeners() left exactly these behind
            // for listeners that nothing replaces or decorates.
            if (! is_array($listener) || ! is_object($listener[0] ?? null)
                || get_class($listener[0]) !== $class || ($listener[1] ?? null) !== 'handle') {
                $reason = "the listener {$class} is replaced or not resolved";
                return null;
            }
        }

        return new self($worker, $app, $client, $events, $registered);
    }

    private function __construct(
        private Worker $worker,
        Application $app,
        private Client $client,
        Dispatcher $events,
        array $registered,
    ) {
        $this->app = $app;
        $this->events = $events;
        foreach (HAMSTER_CYCLE_LISTENERS as $index => $class) {
            $this->listeners[$class] = $registered[$index][0];
        }
        $this->extraListeners = array_slice($registered, count(HAMSTER_CYCLE_LISTENERS));
        $raw = $events->getRawListeners();
        foreach ([RequestReceived::class, RequestHandled::class, RequestTerminated::class, Terminating::class] as $event) {
            $names = $this->names[$event] = [$event, ...array_values(class_implements($event) ?: [])];
            $this->reviewed[$event] = array_map(static fn (string $name) => $raw[$name] ?? null, $names);
        }
        // The dispatcher calls such a listener as it is; one named by its
        // class it would have to make first.
        $this->afterRequest = array_merge(...array_filter($this->reviewed[RequestTerminated::class]));
        foreach ($this->afterRequest as $listener) {
            if (is_string($listener) || (is_array($listener) && is_string($listener[0] ?? ''))) {
                $this->afterRequest = null;
                break;
            }
        }

        $octane = (clone $app)->make('octane');
        $this->mayHaveRoutes = get_class($octane) !== Laravel\Octane\Octane::class || $octane->getRoutes() !== [];

        $kernel = $app->make(KernelContract::class);
        $this->terminatesKernel = $kernel instanceof Kernel;
        foreach (['terminate', 'terminateMiddleware', 'gatherRouteMiddleware', 'parseMiddleware'] as $method) {
            $this->terminatesKernel = $this->terminatesKernel
                && (new ReflectionMethod($kernel, $method))->getDeclaringClass()->getName() === Kernel::class;
        }
        foreach ($app->getProviders(Carbon\Laravel\ServiceProvider::class) as $provider) {
            $this->carbon = $provider;
            break;
        }

        $this->bootRequest = property_exists(Worker::class, 'bootRequest')
            ? Closure::bind(static fn (Worker $worker) => $worker->bootRequest, null, Worker::class)($worker)
            : null;
        $this->handledCallbacks = Closure::bind(
            static fn (Worker $worker): array => $worker->requestHandledCallbacks,
            null,
            Worker::class
        );
        $this->workerError = Closure::bind(
            static fn (Worker $worker, mixed ...$arguments) => $worker->handleWorkerError(...$arguments),
            null,
            Worker::class
        );
        // The container's own tables, read once per request instead of
        // through a make() or resolved() call per service.
        $this->container = Closure::bind(static fn (Application $app): array => [
            $app->instances,
            $app->resolved,
            $app->aliases,
            $app->globalBeforeResolvingCallbacks === [] && $app->beforeResolvingCallbacks === [],
        ], null, Application::class);
        // What Application::bound() looks at.
        $this->bindings = Closure::bind(static fn (Application $app): array => [
            $app->bindings,
            $app->instances,
            $app->aliases,
            $app->deferredServices,
        ], null, Application::class);
        $this->quiet = Closure::bind(static function (Dispatcher $events, array $names, array $reviewed): bool {
            if ($events->wildcards !== []) {
                return false;
            }
            foreach ($names as $index => $name) {
                if (($events->listeners[$name] ?? null) !== $reviewed[$index]) {
                    return false;
                }
            }

            return true;
        }, null, Dispatcher::class);
        $this->middleware = Closure::bind(
            static fn (Kernel $kernel): array => [$kernel->router, $kernel->middleware],
            null,
            Kernel::class
        );
        // Whether the kernel's start time, which only duration handlers use,
        // is all that Kernel::terminate() still has to deal with.
        $this->finishKernel = Closure::bind(static function (Kernel $kernel): bool {
            if ($kernel->requestLifecycleDurationHandlers !== []) {
                return false;
            }
            $kernel->requestStartedAt = null;

            return true;
        }, null, Kernel::class);
        $this->forgetRoute = Closure::bind(static function (Router $router): void {
            $router->currentRequest = null;
        }, null, Router::class);
    }

    /** Worker::handle(), for a client that serves no static files. */
    public function handle(Request $request, RequestContext $context): void
    {
        $app = $this->app;
        [$sandbox, $received, $config] = $this->next ?? [null, null, null];
        $this->next = null;
        if ($sandbox === null) {
            CurrentApplication::set($sandbox = clone $app);
        }
        try {
            $responded = false;
            ob_start();

            $response = $this->respondTo($sandbox, $request, $received, $config);

            $output = ob_get_contents();
            if (ob_get_level()) {
                ob_end_clean();
            }

            $this->client->respond($context, new OctaneResponse($response, $output));
            $responded = true;

            foreach (($this->handledCallbacks)($this->worker) as $callback) {
                $callback($request, $response, $sandbox);
            }
            $this->terminate($sandbox, $request, $response);
        } catch (Throwable $error) {
            ($this->workerError)($this->worker, $error, $sandbox, $request, $context, $responded);
        } finally {
            $sandbox->flush();

            $engines = $app->make('view.engine.resolver');
            $engines->forget('blade');
            $engines->forget('php');

            if ($this->bootRequest !== null) {
                $app->instance('request', $this->bootRequest);
                ($this->forgetRoute)($app->make('router'));
                if ($app->resolved('auth')) {
                    $app->make('auth')->forgetGuards();
                }
            }

            unset($sandbox, $received, $config, $context, $request, $response, $output, $error);
            CurrentApplication::set($app);
        }
    }

    /**
     * Does what no request has a part in of the next one's preparation: its
     * sandbox and every reset. Called once a request is answered and cleaned
     * up, so that this work overlaps the wait for the next one. Nothing of
     * the application runs before that request arrives. When this fails, or
     * the application has to see the event itself, handle() does it all.
     */
    public function prepareNext(): void
    {
        $this->forgetNext();
        try {
            CurrentApplication::set($sandbox = clone $this->app);
            [$services, $resolved, $aliases, $unhooked] = ($this->container)($sandbox);
            if ($unhooked && $this->isQuiet($services, RequestReceived::class)) {
                // Octane's listeners for these steps do not look at the
                // request, which is only here to make the event.
                $received = new RequestReceived($this->app, $sandbox, $this->noRequest ??= new Request());
                $this->next = [$sandbox, $received, $this->prepare($received, $services, $resolved, $aliases)];
            }
        } catch (Throwable) {
            // The same step runs again with the request, and fails there.
        }
        if ($this->next === null) {
            CurrentApplication::set($this->app);
        }
    }

    /** Drops what prepareNext() made. Call before anything but handle() uses the application. */
    public function forgetNext(): void
    {
        if ($this->next !== null) {
            $this->next = null;
            CurrentApplication::set($this->app);
        }
    }

    /** ApplicationGateway::handle(). */
    private function respondTo(
        Application $sandbox,
        Request $request,
        ?RequestReceived $received,
        ?object $config
    ): Symfony\Component\HttpFoundation\Response {
        $request->enableHttpMethodParameterOverride();

        [$services, $resolved, $aliases, $unhooked] = ($this->container)($sandbox);
        if ($unhooked && $this->isQuiet($services, RequestReceived::class)) {
            if ($received === null) {
                $received = new RequestReceived($this->app, $sandbox, $request);
                $config = $this->prepare($received, $services, $resolved, $aliases);
            } else {
                $received->request = $request;
            }
            $this->receive($received, $config);
        } else {
            $this->dispatch($sandbox, new RequestReceived($this->app, $sandbox, $request));
        }

        // Asking a sandbox for an Octane instance the application never
        // resolved builds one, and such an instance has no routes.
        $routed = isset($services['octane']) ? $services['octane']->getRoutes() !== [] : $this->mayHaveRoutes;
        if ($routed && Laravel\Octane\Facades\Octane::hasRouteFor($request->getMethod(), '/' . $request->path())) {
            return Laravel\Octane\Facades\Octane::invokeRoute($request, $request->getMethod(), '/' . $request->path());
        }

        $response = $sandbox->make(KernelContract::class)->handle($request);
        if (! $this->isSilent($sandbox, RequestHandled::class)) {
            $this->dispatch($sandbox, new RequestHandled($sandbox, $request, $response));
        }

        return $response;
    }

    /** ApplicationGateway::terminate(). */
    private function terminate(Application $sandbox, Request $request, object $response): void
    {
        $kernel = $sandbox->make(KernelContract::class);
        if ($this->terminatesKernel && $kernel instanceof Kernel) {
            $this->terminateKernel($sandbox, $kernel, $request, $response);
        } else {
            $kernel->terminate($request, $response);
        }

        $event = new RequestTerminated($this->app, $sandbox, $request, $response);
        if ($this->afterRequest !== null && $sandbox->make('events') === $this->events
            && ($this->quiet)($this->events, $this->names[RequestTerminated::class], $this->reviewed[RequestTerminated::class])) {
            foreach ($this->afterRequest as $listener) {
                if ($listener($event) === false) {
                    break;
                }
            }
        } else {
            $this->dispatch($sandbox, $event);
        }

        $route = $request->route();
        if ($route instanceof Route && method_exists($route, 'flushController')) {
            $route->flushController();
        }
    }

    /** Kernel::terminate() and the methods it calls. */
    private function terminateKernel(Application $sandbox, Kernel $kernel, Request $request, object $response): void
    {
        if (! $this->isSilent($sandbox, Terminating::class)) {
            $sandbox['events']->dispatch(new Terminating);
        }

        $middlewares = $sandbox->shouldSkipMiddleware() ? [] : $this->middlewareOf($kernel, $request);
        [$bindings, $instances, $aliases, $deferred] = ($this->bindings)($sandbox);
        foreach ($middlewares as $middleware) {
            if (! is_string($middleware)) {
                continue;
            }
            $name = $this->endless[$middleware] ?? $this->endlessMiddleware($middleware);
            if ($name === null) {
                $name = explode(':', $middleware, 2)[0];
            } elseif (! isset($bindings[$name]) && ! isset($instances[$name])
                && ! isset($aliases[$name]) && ! isset($deferred[$name])) {
                continue;
            }
            $instance = $sandbox->make($name);
            if (method_exists($instance, 'terminate')) {
                $instance->terminate($request, $response);
            }
        }

        $sandbox->terminate();

        if (! ($this->finishKernel)($kernel)) {
            $this->runDurationHandlers($sandbox, $kernel, $request, $response);
        }
    }

    /**
     * The middleware of the request's route, then the kernel's own.
     *
     * The router has just worked out the former to run the route, by names,
     * groups and priorities that seldom change, so its answer is kept for as
     * long as they are the same.
     */
    private function middlewareOf(Kernel $kernel, Request $request): array
    {
        [$router, $global] = ($this->middleware)($kernel);
        $route = $request->route();
        if (! $route) {
            return $global;
        }
        if (get_class($router) !== Router::class) {
            return [...$router->gatherRouteMiddleware($route), ...$global];
        }
        $own = $route->gatherMiddleware();
        $excluded = $route->excludedMiddleware();
        $key = '';
        foreach ([...$own, '-', ...$excluded] as $name) {
            if (! is_string($name)) {
                return [...$router->gatherRouteMiddleware($route), ...$global];
            }
            $key .= $name . "\n";
        }
        $rules = [$router->getMiddleware(), $router->getMiddlewareGroups(), $router->middlewarePriority, $global];
        [$knownRules, $middleware] = $this->gathered[$key] ?? [null, []];
        if ($knownRules !== $rules) {
            $middleware = [...$router->gatherRouteMiddleware($route), ...$global];
            if (count($this->gathered) >= 1024) {
                $this->gathered = [];
            }
            $this->gathered[$key] = [$rules, $middleware];
        }

        return $middleware;
    }

    /**
     * The class of a middleware that has no terminate() method, or null.
     * Only a container binding could make something else of its name.
     */
    private function endlessMiddleware(string $middleware): ?string
    {
        $name = explode(':', $middleware, 2)[0];
        if (! class_exists($name) || method_exists($name, 'terminate')) {
            return null;
        }
        if (count($this->endless) >= 1024) {
            $this->endless = [];
        }

        return $this->endless[$middleware] = $name;
    }

    /** The rest of Kernel::terminate(), for an application with such handlers. */
    private function runDurationHandlers(Application $sandbox, Kernel $kernel, Request $request, object $response): void
    {
        Closure::bind(function () use ($sandbox, $request, $response): void {
            if ($this->requestStartedAt === null) {
                return;
            }
            $this->requestStartedAt->setTimezone($sandbox['config']->get('app.timezone') ?? 'UTC');
            foreach ($this->requestLifecycleDurationHandlers as ['threshold' => $threshold, 'handler' => $handler]) {
                $end ??= Illuminate\Support\Carbon::now();
                if ($this->requestStartedAt->diffInMilliseconds($end) > $threshold) {
                    $handler($this->requestStartedAt, $request, $response);
                }
            }
            $this->requestStartedAt = null;
        }, $kernel, Kernel::class)();
    }

    /** DispatchesEvents::dispatchEvent(). */
    private function dispatch(Application $app, object $event): void
    {
        if ($app->bound(DispatcherContract::class)) {
            $app[DispatcherContract::class]->dispatch($event);
        }
    }

    /** Whether dispatching this event would reach the listeners reviewed at boot and no other. */
    private function isQuiet(array $services, string $event): bool
    {
        return ($services['events'] ?? null) === $this->events
            && ($this->quiet)($this->events, $this->names[$event], $this->reviewed[$event]);
    }

    /** Whether dispatching this event would reach no listener at all. */
    private function isSilent(Application $sandbox, string $event): bool
    {
        return array_filter($this->reviewed[$event]) === []
            && $sandbox->make('events') === $this->events
            && ($this->quiet)($this->events, $this->names[$event], $this->reviewed[$event]);
    }

    /**
     * What Octane's default RequestReceived listeners do, in their order, up
     * to the first that looks at the request. Returns the sandbox's config.
     *
     * $services holds the container's instances. A service without one that
     * was resolved before, or that is an alias, goes to Octane's listener,
     * which asks the container for it; Octane's listeners skip any other.
     */
    private function prepare(RequestReceived $event, array $services, array $resolved, array $aliases): object
    {
        $app = $this->app;
        $sandbox = $event->sandbox;
        // CreateConfigurationSandbox, CreateUrlGeneratorSandbox
        $sandbox->instance('config', $config = clone ($services['config'] ?? $sandbox['config']));
        $sandbox->instance('url', clone ($services['url'] ?? $sandbox['url']));

        $this->runOctane($event, $services, $resolved, $aliases, [
            Listeners\GiveNewApplicationInstanceToAuthorizationGate::class => Illuminate\Contracts\Auth\Access\Gate::class,
            Listeners\GiveNewApplicationInstanceToBroadcastManager::class => Illuminate\Broadcasting\BroadcastManager::class,
        ]);

        $database = $services['db'] ?? null;
        if ($database !== null) {
            if (method_exists($database, 'setApplication')) {
                $database->setApplication($sandbox);
            }
        } else {
            $this->runOctane($event, $services, $resolved, $aliases, [
                Listeners\GiveNewApplicationInstanceToDatabaseManager::class => 'db',
            ]);
        }

        $session = isset($services['session']) ? $services['session']->driver() : null;
        if ($session !== null) {
            $handler = $session->getHandler();
            if ($handler instanceof Illuminate\Session\DatabaseSessionHandler && method_exists($handler, 'setContainer')) {
                $handler->setContainer($sandbox);
            }
        } else {
            $this->runOctane($event, $services, $resolved, $aliases, [
                Listeners\GiveNewApplicationInstanceToDatabaseSessionHandler::class => 'session',
            ]);
        }

        $this->runOctane($event, $services, $resolved, $aliases, [
            Listeners\GiveNewApplicationInstanceToFilesystemManager::class => 'filesystem',
        ]);

        // GiveNewApplicationInstanceToHttpKernel
        ($services[KernelContract::class] ?? $sandbox->make(KernelContract::class))->setApplication($sandbox);

        $log = $services['log'] ?? null;
        if ($log !== null) {
            if (method_exists($log, 'setApplication')) {
                $log->setApplication($sandbox);
            }
        } else {
            $this->runOctane($event, $services, $resolved, $aliases, [
                Listeners\GiveNewApplicationInstanceToLogManager::class => 'log',
            ]);
        }

        $this->runOctane($event, $services, $resolved, $aliases, [
            Listeners\GiveNewApplicationInstanceToMailManager::class => 'mail.manager',
            Listeners\GiveNewApplicationInstanceToNotificationChannelManager::class => Illuminate\Notifications\ChannelManager::class,
            Listeners\GiveNewApplicationInstanceToPipelineHub::class => Illuminate\Contracts\Pipeline\Hub::class,
        ]);

        $cache = $services['cache'] ?? null;
        if ($cache !== null) {
            if (method_exists($cache, 'setApplication')) {
                $cache->setApplication($sandbox);
            }
        } else {
            $this->runOctane($event, $services, $resolved, $aliases, [
                Listeners\GiveNewApplicationInstanceToCacheManager::class => 'cache',
            ]);
        }

        // GiveNewApplicationInstanceToSessionManager does nothing.
        $this->runOctane($event, $services, $resolved, $aliases, [
            Listeners\GiveNewApplicationInstanceToQueueManager::class => 'queue',
        ]);

        if (isset($services['router'], $services['routes']) && get_class($services['routes']) === RouteCollection::class) {
            $services['router']->setContainer($sandbox);
            foreach ($services['routes']->getRoutes() as $route) {
                $route->setContainer($sandbox);
            }
        } else {
            $this->runOctane($event, $services, $resolved, $aliases, [
                Listeners\GiveNewApplicationInstanceToRouter::class => 'router',
            ]);
        }

        $this->runOctane($event, $services, $resolved, $aliases, [
            Listeners\GiveNewApplicationInstanceToValidationFactory::class => 'validator',
        ]);

        if (isset($services['view'])) {
            $services['view']->setContainer($sandbox);
            $services['view']->share('app', $sandbox);
        } else {
            $this->runOctane($event, $services, $resolved, $aliases, [
                Listeners\GiveNewApplicationInstanceToViewFactory::class => 'view',
            ]);
        }

        if ($database !== null) {
            // FlushDatabaseRecordModificationState, FlushDatabaseQueryLog,
            // RefreshQueryDurationHandling
            foreach ($database->getConnections() as $connection) {
                $connection->forgetRecordModificationState();
                $connection->flushQueryLog();
                if (method_exists($connection, 'resetTotalQueryDuration')
                    && method_exists($connection, 'allowQueryDurationHandlersToRunAgain')) {
                    $connection->resetTotalQueryDuration();
                    $connection->allowQueryDurationHandlersToRunAgain();
                }
            }
        } else {
            $this->runOctane($event, $services, $resolved, $aliases, [
                Listeners\FlushDatabaseRecordModificationState::class => 'db',
                Listeners\FlushDatabaseQueryLog::class => 'db',
                Listeners\RefreshQueryDurationHandling::class => 'db',
            ]);
        }

        // FlushArrayCache
        if ($config->get('cache.stores.array')) {
            $sandbox->make('cache')->store('array')->flush();
        }

        if ($log !== null && get_class($log) === Illuminate\Log\LogManager::class && ($channels = $log->getChannels()) !== []) {
            // FlushLogContext: LogManager::withoutContext() covers every
            // channel, the default one included. FlushMonologState.
            $log->flushSharedContext();
            $log->withoutContext();
            foreach ($channels as $channel) {
                $logger = $channel->getLogger();
                if ($logger instanceof Monolog\ResettableInterface) {
                    $logger->reset();
                }
            }
        } else {
            $this->runOctane($event, $services, $resolved, $aliases, [
                Listeners\FlushLogContext::class => 'log',
                Listeners\FlushMonologState::class => 'log',
            ]);
        }

        // FlushOnce, FlushStrCache
        Illuminate\Support\Once::flush();
        Illuminate\Support\Str::flushCache();

        $translator = $services['translator'] ?? null;
        if ($translator !== null) {
            if ($translator instanceof Illuminate\Support\NamespacedItemResolver) {
                $translator->flushParsedKeys();
            }
        } else {
            $this->runOctane($event, $services, $resolved, $aliases, [
                Listeners\FlushTranslatorCache::class => 'translator',
            ]);
        }

        $this->runOctane($event, $services, $resolved, $aliases, [
            Listeners\FlushVite::class => Illuminate\Foundation\Vite::class,
            Listeners\PrepareInertiaForNextOperation::class => Inertia\ResponseFactory::class,
            Listeners\PrepareLivewireForNextOperation::class => Livewire\LivewireManager::class,
            Listeners\PrepareScoutForNextOperation::class => Laravel\Scout\EngineManager::class,
            Listeners\PrepareSocialiteForNextOperation::class => Laravel\Socialite\Contracts\Factory::class,
        ]);

        // FlushLocaleState
        $translator ??= $sandbox->make('translator');
        $translator->setLocale($config->get('app.locale'));
        $translator->setFallback($config->get('app.fallback_locale'));
        (new Carbon\Laravel\ServiceProvider($app))->updateLocale();
        $this->carbon?->setAppGetter(static fn () => $sandbox);

        if (isset($services['cookie'])) {
            $services['cookie']->flushQueuedCookies();
        } else {
            $this->runOctane($event, $services, $resolved, $aliases, [
                Listeners\FlushQueuedCookies::class => 'cookie',
            ]);
        }

        if ($session !== null) {
            // FlushSessionState
            $session->flush();
            $session->regenerate();
        } else {
            $this->runOctane($event, $services, $resolved, $aliases, [
                Listeners\FlushSessionState::class => 'session',
            ]);
        }

        if (isset($services['auth'])) {
            // FlushAuthenticationState
            $sandbox->forgetInstance('auth.driver');
            $services['auth']->setApplication($sandbox);
            $services['auth']->forgetGuards();
        } else {
            $this->listeners[Listeners\FlushAuthenticationState::class]->handle($event);
        }

        return $config;
    }

    /** The rest of what prepare() does, with the request. */
    private function receive(RequestReceived $event, object $config): void
    {
        if ($config->get('octane.https')) {
            $this->listeners[Listeners\EnforceRequestScheme::class]->handle($event);
        }
        $this->listeners[Listeners\EnsureRequestServerPortMatchesScheme::class]->handle($event);

        // GiveNewRequestInstanceToApplication, GiveNewRequestInstanceToPaginator
        $this->app->instance('request', $event->request);
        $event->sandbox->instance('request', $event->request);
        Illuminate\Pagination\PaginationState::resolveUsing($event->sandbox);

        if ($this->extraListeners !== []) {
            $this->runExtraListeners($event);
        }
    }

    /**
     * Calls the given listeners of Octane whose service this worker has used.
     *
     * @param array<class-string, string> $listeners each listener's service
     */
    private function runOctane(
        RequestReceived $event,
        array $services,
        array $resolved,
        array $aliases,
        array $listeners
    ): void {
        foreach ($listeners as $listener => $service) {
            if (isset($services[$service]) || isset($resolved[$service]) || isset($aliases[$service])) {
                $this->listeners[$listener]->handle($event);
            }
        }
    }

    /** The application's own listeners, as Dispatcher::invokeListeners() calls them. */
    private function runExtraListeners(RequestReceived $event): void
    {
        $listeners = array_map(fn ($listener) => $this->events->makeListener($listener), $this->extraListeners);
        foreach ($listeners as $listener) {
            if ($listener(RequestReceived::class, [$event]) === false) {
                return;
            }
        }
    }
}
