<?php

declare(strict_types=1);

/**
 * PHP state that belongs to the process, put back after every request.
 *
 * Under PHP-FPM or mod_php the end of a request undoes what the request
 * changed in PHP itself: limits, locale, the open session. A worker's process
 * goes on, so without this the next request, from any client, would run with
 * the last one's changes. The baseline is what the application left behind
 * when it had booted.
 *
 * Only state with one meaning for every application is here. Other ini
 * settings stay as they are: a service may set one once, when it is first
 * built, and is then reused (Symfony's session storage does that). A seed an
 * application gives mt_srand() stays too, as reading it back is not possible
 * and a new one costs more than the rest of this together. What this costs is
 * about ten getters per request, about a microsecond.
 */
final class HamsterProcessState
{
    private string $executionTime;

    private string $memoryLimit;

    private int $errorReporting;

    private string $locale;

    private string $timezone;

    private string $workingDirectory;

    private int $umask;

    private ?string $encoding;

    private ?bool $xmlErrors;

    private bool $sessions;

    /**
     * @param bool $reportSessions whether to say that a native session was
     *     left open. Symfony is built on native sessions and sets their cookie
     *     itself, so there it means nothing.
     */
    public function __construct(private readonly string $label, private bool $reportSessions = true)
    {
        $this->executionTime = (string) ini_get('max_execution_time');
        $this->memoryLimit = (string) ini_get('memory_limit');
        $this->errorReporting = error_reporting();
        $this->locale = (string) setlocale(LC_ALL, '0');
        $this->timezone = date_default_timezone_get();
        $workingDirectory = getcwd();
        if ($workingDirectory === false) {
            throw new RuntimeException('cannot record the worker working directory');
        }
        $this->workingDirectory = $workingDirectory;
        $this->umask = umask();
        $this->encoding = function_exists('mb_internal_encoding') ? (string) mb_internal_encoding() : null;
        $this->xmlErrors = function_exists('libxml_use_internal_errors') ? libxml_use_internal_errors() : null;
        $this->sessions = function_exists('session_status');
    }

    /**
     * Throws when the worker can no longer be trusted with another request;
     * the caller lets it end, and the server starts a new one.
     */
    public function restore(): void
    {
        if ($this->sessions) {
            $this->endSession();
        }

        // set_time_limit() starts a timer that would otherwise go off in some
        // later request and end the worker there: after that much CPU time,
        // or on Windows that much time of any kind.
        if (ini_get('max_execution_time') !== $this->executionTime) {
            set_time_limit((int) $this->executionTime);
        }
        // Refused while more than the limit is in use; the next request's end
        // tries again.
        if (ini_get('memory_limit') !== $this->memoryLimit) {
            @ini_set('memory_limit', $this->memoryLimit);
        }
        if (error_reporting() !== $this->errorReporting) {
            error_reporting($this->errorReporting);
        }
        if (setlocale(LC_ALL, '0') !== $this->locale) {
            setlocale(LC_ALL, $this->locale);
        }
        if (date_default_timezone_get() !== $this->timezone
            && ! date_default_timezone_set($this->timezone)) {
            throw new RuntimeException('cannot restore the worker default timezone');
        }
        if (getcwd() !== $this->workingDirectory && ! chdir($this->workingDirectory)) {
            throw new RuntimeException('cannot restore the worker working directory');
        }
        if (umask() !== $this->umask) {
            umask($this->umask);
        }
        if ($this->encoding !== null && mb_internal_encoding() !== $this->encoding) {
            mb_internal_encoding($this->encoding);
        }
        if ($this->xmlErrors !== null) {
            libxml_clear_errors();
            libxml_use_internal_errors($this->xmlErrors);
        }
        error_clear_last();
        // What the last file looked like, which PHP remembers for a request.
        clearstatcache();
    }

    /**
     * Ends a native PHP session the application left open, and forgets it.
     *
     * session_start() works in a worker but cannot send its cookie, and an
     * active session outlives the request: the next one, from any client,
     * would find it started and read the same $_SESSION.
     */
    private function endSession(): void
    {
        if (session_status() === PHP_SESSION_ACTIVE) {
            session_write_close();
            if ($this->reportSessions) {
                $this->reportSessions = false;
                fwrite(STDERR, "{$this->label}: the application started a native PHP session; it cannot set its cookie in a worker and was closed after the request (reported once per worker)\n");
            }
        }
        if (isset($_SESSION) && $_SESSION !== []) {
            $_SESSION = [];
        }
        if (session_id() !== '') {
            session_id('');
        }
    }
}
