# frozen_string_literal: true

module Temper
  # A cheap façade over the process-global connection. Holds a credential and
  # nothing else; constructing one does no I/O, so a Puma request can build one
  # per user and a Sidekiq process can memoize one.
  class Client
    MAX_READ_ATTEMPTS = 3
    # 200ms, 400ms -- mirroring MAX_ATTEMPTS and the backoff in
    # crates/temper-client/src/http.rs.
    DEFAULT_BACKOFF = ->(attempt) { sleep(0.2 * (2**(attempt - 1))) }

    def initialize(credentials:, backoff: DEFAULT_BACKOFF)
      @credentials = credentials
      @backoff = backoff
    end

    # Assert the machine profile resolved, and report what it can reach, rather
    # than discovering it on the first write.
    #
    # Authentication is not authorization. A minted M2M token does not even yield a
    # profile on its own: the client_id must already be registered (lookup-or-401 --
    # there is no JIT-create branch), and then, without a cogmap write grant and team
    # membership, every call authenticates cleanly and 403s.
    def whoami
      call(idempotent: true) { |api| Generated::ProfileApi.new(api).get_profile }
    end

    def resources
      @resources ||= Resources.new(self)
    end

    def contexts
      @contexts ||= Contexts.new(self)
    end

    def cognitive_maps
      @cognitive_maps ||= CognitiveMaps.new(self)
    end

    # SearchParams names the field `query`, not `q`.
    def search(query, **opts)
      params = Generated::SearchParams.new({ query: query }.merge(opts))
      call(idempotent: true) { |api| Generated::SearchApi.new(api).search(params) }
    end

    def graph
      @graph ||= Graph.new(self)
    end

    # The one seam every surface module goes through.
    #
    #   idempotent: true  => a safe method. 5xx and transport failures retry.
    #   idempotent: false => a write. NEVER auto-retried.
    #
    # A 429 is never re-sent, read or write: inside the server's Retry-After it meets the same
    # refusal. It is raised as RateLimited, whose #retry_after holds the wait the answer named.
    #
    # A 401 is repaired once, for reads and writes alike: re-authenticating is not
    # re-submitting. A credential that cannot refresh (BearerToken, Ambient) gets the
    # server's 401 back untouched after exactly one request.
    #
    # An Ambient credential binds the gem's private "no token, on purpose" marker -- a
    # binding, not "leave whatever is there", so an enclosing Temper.with_token cannot
    # leak into the call -- and the connection then sends no Authorization header at
    # all, a caller-supplied one included. Any other credential must produce a token: a
    # #token that returns anything but a non-empty String raises ArgumentError before a
    # request is made.
    def call(idempotent: false, &block)
      attempt = 0
      reminted = false

      begin
        attempt += 1
        with_credential { block.call(Temper.api_client) }
      rescue Generated::ApiError => e
        error = ErrorMapper.call(e)

        if repair_credentials?(error, reminted)
          reminted = true
          retry
        end

        raise error unless retryable_read?(error, idempotent, attempt)

        @backoff.call(attempt)
        retry
      end
    end

    private

    def ambient? = @credentials.is_a?(Credentials::Ambient)

    def with_credential(&)
      return Temper.send(:with_ambient_binding, &) if ambient?

      Temper.with_token(@credentials.token, &)
    end

    # Asking a credential that cannot mint to refresh would replace temper's real 401 --
    # the body a human is trying to read -- with a message about the client's own
    # plumbing. temper-py and temper-ts ask first for the same reason. A caller's own
    # strategy that predates #can_refresh? keeps the old behaviour: it is asked.
    def repair_credentials?(error, reminted)
      return false unless error.is_a?(Unauthorized) && !reminted
      return false unless can_refresh?

      @credentials.refresh!
      true
    end

    def can_refresh?
      return false if ambient?
      return true unless @credentials.respond_to?(:can_refresh?)

      @credentials.can_refresh?
    end

    def retryable_read?(error, idempotent, attempt)
      return false if error.is_a?(RateLimited)

      idempotent && error.is_a?(TransientError) && attempt < MAX_READ_ATTEMPTS
    end
  end
end
