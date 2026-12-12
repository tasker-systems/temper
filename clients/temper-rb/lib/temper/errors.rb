# frozen_string_literal: true

require 'json'
require 'time'

module Temper
  class Error < StandardError
    attr_reader :status, :code, :details

    def initialize(message = nil, status: nil, code: nil, details: nil)
      super(message)
      @status = status
      @code = code
      @details = details
    end
  end

  # Let these escape: Sidekiq retries a job whose exception escapes.
  class TransientError < Error; end

  # A 429: a rate limit refused the request. Client#call never re-sends one, read or write.
  #
  # #retry_after is the wait the answer's Retry-After named, in whole seconds: delay-seconds as
  # sent, or an HTTP-date counted down from now (a part-second rounds up, a date already past is
  # 0). nil means the answer named no wait: no header, or one that is neither form. Send the
  # request again no sooner than #retry_after seconds from now. #code is "TOO_MANY_REQUESTS" when
  # the refusal is temper's own per-principal budget; a 429 from in front of the API (an edge
  # limit, a proxy) may carry no envelope and no Retry-After, so #code and #retry_after are nil.
  #
  # Transient: the same request can succeed once the wait has passed, so a job that lets it
  # escape is retried by its own queue.
  class RateLimited < TransientError
    attr_reader :retry_after

    def initialize(message = nil, retry_after: nil, **kwargs)
      super(message, **kwargs)
      @retry_after = retry_after
    end
  end

  class ServerError < TransientError; end
  class ConnectionError < TransientError; end

  # Rescue these: retrying will not help. Dead-letter them.
  class PermanentError < Error; end

  class Unauthorized < PermanentError; end
  class Forbidden < PermanentError; end

  # The one error whose `#details` is a typed payload rather than a free-form blob: the server
  # says *why* it refused, so a worker can tell "never granted" from "granted and then revoked"
  # without matching on the message string.
  class SystemAccessRequired < Forbidden
    # The refusal as a generated model — `Denied`, `Revoked`, `IllegalTransition`, and so on.
    #
    # `nil` means this build cannot name the refusal: either the server sent none (it predates the
    # typed 403) or it sent a kind added after this gem was generated. Reach for #refusal_kind in
    # that case — a name we cannot resolve is still worth logging.
    def refusal
      raw = refusal_hash
      # The generated oneOf dispatcher matches on SYMBOL keys, because the ApiClient deserializes
      # with symbolize_names. #details comes off the error envelope with string keys, and feeding
      # those in resolves to nil SILENTLY — so the symbolize belongs here, once, not in every
      # caller. The refusal payload is flat, so shallow is sufficient.
      raw && Temper::Generated::Refusal.build(raw.transform_keys(&:to_sym))
    end

    # The refusal's discriminator as the server sent it, resolvable or not.
    def refusal_kind
      refusal_hash&.fetch('kind', nil)
    end

    private

    def refusal_hash
      return nil unless details.is_a?(Hash)

      raw = details['refusal']
      raw.is_a?(Hash) ? raw : nil
    end
  end

  class NotFound < PermanentError; end
  class Conflict < PermanentError; end
  class BadRequest < PermanentError; end

  # A guarded write (`expect`, `expect.body` or `If-Match`) found the resource other than it
  # expected, so nothing was written. Permanent because the same request is refused again: the
  # caller re-reads and decides. A claim whose `current` equals the value it wrote is the caller's
  # own earlier attempt having landed, not a loss -- compare before treating it as one.
  class PreconditionFailed < PermanentError
    def initialize(message = nil, precondition: nil, **kwargs)
      super(message, **kwargs)
      @precondition_hash = precondition.is_a?(Hash) ? precondition : nil
    end

    # The refusal's `error.precondition` as a generated model, or `nil` when the server sent none.
    def precondition
      @precondition_hash && Temper::Generated::PreconditionFailure.build_from_hash(@precondition_hash)
    end

    # Every expectation that did not hold, each with `tier`, `key` (absent on a body entry),
    # `expected` and `current` (`nil`: absent now). Empty when the server sent no payload.
    def failed
      precondition&.failed || []
    end
  end

  # Translates the generated core's one flat ApiError into the tree above.
  #
  # The split is load-bearing rather than decorative: a 409 classified transient
  # spins a Sidekiq job forever, and a 503 classified permanent is silently
  # dropped.
  module ErrorMapper
    SYSTEM_ACCESS_REQUIRED = 'SYSTEM_ACCESS_REQUIRED'

    # 422 is mostly axum's serde rejection, a plain-text body. /api/query and
    # /api/data-artifacts/ask answer UNREADABLE_PLAN in the envelope, and the two
    # finalize doors a content-hash mismatch.
    # 403, 412 and 429 are not here: each needs more than the status to classify.
    STATUS_CLASSES = {
      400 => BadRequest,
      401 => Unauthorized,
      404 => NotFound,
      409 => Conflict,
      422 => BadRequest
    }.freeze

    module_function

    def call(api_error)
      status = api_error.code
      code, message, details, precondition = parse_envelope(api_error.response_body)
      # ApiError#message decorates itself with status/headers/body when it has
      # them. A transport failure has none, so this fallback stays clean.
      message ||= api_error.message
      kwargs = { status: status, code: code, details: details }

      # A nil status means the generated ApiClient rescued a Faraday transport
      # failure (timeout / connection refused) and re-raised it code-less.
      return ConnectionError.new(message, **kwargs) if status.nil?
      return PreconditionFailed.new(message, precondition: precondition, **kwargs) if status == 412

      build(status, message, code, kwargs, api_error)
    end

    def build(status, message, code, kwargs, api_error)
      # 403 discriminates on error.code; 429 carries Retry-After. Everything else
      # classifies off the status alone.
      return forbidden(code, message, kwargs) if status == 403
      return RateLimited.new(message, retry_after: retry_after_of(api_error), **kwargs) if status == 429

      klass = STATUS_CLASSES[status] || (server_error?(status) ? ServerError : Error)
      klass.new(message, **kwargs)
    end

    def server_error?(status)
      (500..599).cover?(status)
    end

    def forbidden(code, message, kwargs)
      return SystemAccessRequired.new(message, **kwargs) if code == SYSTEM_ACCESS_REQUIRED

      Forbidden.new(message, **kwargs)
    end

    # The server speaks exactly one envelope: {"error":{code,message,details}}, plus
    # `precondition` on a 412.
    # Anything else -- an HTML 502 from a proxy, an undeclared 500 -- degrades to
    # a raw body on #details rather than raising inside the error path.
    #
    # Most 422 bodies are plain text, a few carry the envelope, and 500/503 are
    # declared on no operation, so every body is parsed opportunistically and
    # classified off the raw HTTP status.
    def parse_envelope(body)
      return [nil, nil, nil, nil] if body.nil? || body.to_s.empty?

      parsed = JSON.parse(body.to_s)
      error = parsed.is_a?(Hash) ? parsed['error'] : nil
      return [nil, nil, body, nil] unless error.is_a?(Hash)

      [error['code'], error['message'], error['details'], error['precondition']]
    rescue JSON::ParserError
      [nil, nil, body, nil]
    end

    def retry_after_of(api_error)
      headers = api_error.response_headers || {}
      raw = headers['Retry-After'] || headers['retry-after']
      raw && retry_after_seconds(raw.to_s, Time.now.utc)
    end

    # The wait one Retry-After value names, in whole seconds, or nil when it names none.
    #
    # RFC 9110 allows delay-seconds (what temper's server sends) or an HTTP-date, which an
    # intermediary may send and which counts down from `now`. A part-second rounds up, so the wait
    # is never shorter than the one named, and a date already past is 0. Anything else (a negative
    # or fractional number, prose) names no wait: guessing a duration from it would not be honest.
    def retry_after_seconds(raw, now)
      value = raw.strip
      return Integer(value, 10) if value.match?(/\A\d+\z/)

      [(Time.httpdate(value) - now).ceil, 0].max
    rescue ArgumentError
      nil
    end
  end
end
