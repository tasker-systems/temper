# frozen_string_literal: true

require 'faraday'
require 'json'
require 'uri'

module Temper
  # Two strategies behind one interface, and Ambient, which is not a credential at all.
  # Precedence is not discovered from the environment -- it is the caller's explicit
  # choice; Credentials.from_env reads it only when a caller asks. That avoids, structurally,
  # the drift the steward's temper-auth.ts header documents: its schedules went
  # Connect-first while its MCP connection went M2M-first, so on the Auth0-fronted
  # prod instance the schedules' REST calls silently failed while MCP worked.
  module Credentials
    # A token the caller already holds -- a Puma request serving a signed-in user.
    # No I/O, no refresh.
    class BearerToken
      def initialize(token)
        raise ArgumentError, 'token must be a non-empty String' unless token.is_a?(String) && !token.empty?

        @token = token
      end

      attr_reader :token

      # Client asks before it spends its one 401 repair, so a BearerToken caller gets the
      # server's 401 -- the body a human is trying to read -- rather than this class's.
      def can_refresh? = false

      def refresh!
        raise Unauthorized.new('BearerToken cannot refresh; mint a new token upstream', status: 401)
      end
    end

    # No credential in this process: an egress proxy attaches one in transit.
    #
    # For a host whose proxy adds the Authorization header to requests bound for the API
    # host, so no token is ever in the process. Pass it to Temper::Client as
    # `credentials:`. Every request then leaves with no Authorization header, a 401 is the
    # server's answer and comes back untouched (there is nothing here to refresh), and
    # nothing reads or writes a credential store. Identity comes from the server:
    # Client#whoami. This is the CLI's TEMPER_AUTH=ambient; Client does not read that
    # variable, because choosing a credential is the caller's job (Credentials.from_env
    # reads it when the caller asks).
    #
    # Deliberately has no #token or #refresh!. Those promise a token string, and "no
    # token" is a statement only this class may make: a strategy whose #token could
    # return nil would turn a failed mint into an unauthenticated request.
    class Ambient
      def inspect = '#<Temper::Credentials::Ambient>'
    end

    # A client_credentials machine principal -- a Sidekiq worker.
    #
    # Works against BOTH issuers a temper instance can be fronted by:
    #
    #   * Auth0 (`temper admin machine provision`), where `token_url` is your Auth0
    #     tenant's /oauth/token and `audience` must equal the API's AUTH_AUDIENCE.
    #   * temper's own AS (`temper admin machine issue`, a `tmpr_*` client id), where
    #     `token_url` is your own instance's /oauth/token and `audience` is omitted --
    #     that AS mints with its server-side AS_AUDIENCE and ignores a request-supplied
    #     one entirely.
    #
    # Ported from packages/agent-workflows/steward/agent/lib/temper-auth.ts, the
    # machine-principal caller already running in production: the same TEMPER_M2M_*
    # inputs, `requireEnv` semantics (throw, never default), and a cache keyed on an
    # ABSOLUTE expires_at with a 60s skew.
    #
    # Two deliberate divergences from that reference:
    #
    #   * The cache is mutex-guarded. The steward's is a bare module global, sound
    #     only because a serverless function is single-threaded. Under Puma every
    #     in-flight thread races to mint at expiry.
    #   * #refresh! exists. Refresh-ahead-of-expiry alone is insufficient: the
    #     steward resolves a token once per tick, so a tick outliving its cached
    #     token takes a 401 nothing recovers. A Sidekiq job holding a token across
    #     a long unit of work has precisely that bug. Re-mint ON 401.
    class ClientCredentials
      SKEW_SECONDS = 60
      TOKEN_REQUEST_CONTENT_TYPE = 'application/x-www-form-urlencoded'

      # `audience` is optional because it is Auth0's, not the protocol's. Omit it for a
      # temper-issued credential.
      def initialize(token_url:, client_id:, client_secret:, audience: nil, clock: -> { Time.now },
                     allow_insecure_http: false)
        # The client_secret goes on the wire to this URL on every mint, so the
        # scheme is checked at construction -- refused here, not flagged per mint.
        Validate.require_endpoint(token_url, name: 'token_url',
                                             allow_insecure_http: allow_insecure_http)
        @token_url = require_value(token_url, 'token_url')
        @client_id = require_value(client_id, 'client_id')
        @client_secret = require_value(client_secret, 'client_secret')
        @audience = audience.nil? ? nil : require_value(audience, 'audience')
        @clock = clock
        @mutex = Mutex.new
        @token = nil
        @expires_at = nil
      end

      def token
        @mutex.synchronize do
          mint! if expired?
          @token
        end
      end

      def can_refresh? = true

      def refresh!
        @mutex.synchronize { mint! }
      end

      private

      def require_value(value, name)
        raise ArgumentError, "#{name} must be a non-empty String" unless value.is_a?(String) && !value.empty?

        value
      end

      def expired?
        @token.nil? || @clock.call.to_f >= (@expires_at - SKEW_SECONDS)
      end

      # Caller holds @mutex.
      def mint!
        response = post_token_request
        body = JSON.parse(response.body)
        @token = require_access_token(body, response.status)
        # Absolute, not relative: a duration cannot survive being cached.
        @expires_at = @clock.call.to_f + body.fetch('expires_in').to_i
        @token
      end

      # A 200 without a usable token is a failed mint, not a token: handed on, a nil would
      # send the next request without the caller's identity on it.
      def require_access_token(body, status)
        token = body.is_a?(Hash) ? body['access_token'] : nil
        return token if token.is_a?(String) && !token.empty?

        raise Unauthorized.new("token mint response carried no access_token (#{status})", status: status)
      end

      def post_token_request
        response = Faraday.post(@token_url) do |req|
          req.headers['Content-Type'] = TOKEN_REQUEST_CONTENT_TYPE
          req.body = token_request_body
        end
        return response if response.success?

        raise Unauthorized.new("token mint failed (#{response.status})",
                               status: response.status, details: response.body)
      end

      # RFC 6749 §4 mandates form encoding at the token endpoint. Auth0 also accepts
      # JSON, which is why this sent JSON while Auth0 was the only issuer it faced --
      # and why every test stayed green. Temper's own AS reads the body with
      # `req.formData()`, so a JSON mint never reaches its client_credentials branch.
      # Form-encoding is what both issuers accept.
      def token_request_body
        params = {
          grant_type: 'client_credentials',
          client_id: @client_id,
          client_secret: @client_secret
        }
        # Auth0 requires it; temper's AS ignores a request-supplied audience and mints
        # with its own AS_AUDIENCE. Sending an empty one would be a lie, so omit it.
        params[:audience] = @audience unless @audience.nil?
        URI.encode_www_form(params)
      end
    end

    # What Credentials.from_env resolved: the credential, and TEMPER_DEVICE_ID or nil.
    # Frozen. #inspect names the credential's class only, because the credential types'
    # own #inspect prints their token or secret.
    EnvCredentials = Struct.new(:credentials, :device_id, keyword_init: true) do
      def initialize(**)
        super
        freeze
      end

      def inspect = "#<#{self.class.name} credentials=#{credentials.class.name} device_id=#{device_id.inspect}>"
      alias_method :to_s, :inspect
    end

    AUTH_VAR = 'TEMPER_AUTH'
    TOKEN_VAR = 'TEMPER_TOKEN'
    DEVICE_ID_VAR = 'TEMPER_DEVICE_ID'
    M2M_REQUIRED_VARS = %w[TEMPER_M2M_CLIENT_ID TEMPER_M2M_CLIENT_SECRET TEMPER_M2M_TOKEN_URL].freeze
    M2M_AUDIENCE_VAR = 'TEMPER_M2M_AUDIENCE'
    M2M_VARS = (M2M_REQUIRED_VARS + [M2M_AUDIENCE_VAR]).freeze
    ENV_VARS = ([AUTH_VAR, TOKEN_VAR, DEVICE_ID_VAR] + M2M_VARS).freeze
    AMBIENT_MODE = 'ambient'
    # The CLI's `looks_like_a_mode_name`: short and identifier-shaped is safe to echo.
    # Anything else may be a secret pasted into the wrong variable.
    MODE_NAME = /\A[a-z0-9_-]{1,32}\z/

    # The headless credential contract, read from `env` -- the one place the gem reads an
    # environment, and only when a caller asks. Nothing else in the gem calls this.
    #
    #   1. TEMPER_AUTH=ambient            -> Ambient (refused beside TEMPER_TOKEN or any TEMPER_M2M_*)
    #   2. TEMPER_M2M_CLIENT_ID, _SECRET,
    #      _TOKEN_URL (+ optional _AUDIENCE) -> ClientCredentials (refused beside TEMPER_TOKEN)
    #   3. TEMPER_TOKEN                   -> BearerToken
    #   4. nothing                        -> raises
    #
    # An empty value is unset. Every refusal is an ArgumentError, and no message carries a
    # token or secret: a TEMPER_AUTH value is echoed only when it is shaped like a mode name.
    def self.from_env(env = ENV)
      vars = ENV_VARS.to_h { |name| [name, EnvReader.read(env, name)] }
      EnvCredentials.new(credentials: EnvReader.credential(vars), device_id: vars[DEVICE_ID_VAR])
    end

    # The rules behind Credentials.from_env, each over the already-read variables.
    module EnvReader
      module_function

      # nil when unset or empty. A value that is not valid text is refused, not treated as
      # unset, as the CLI's `read_env_var` does: it is set, just unreadable.
      def read(env, name)
        value = env[name]
        return nil if value.nil?
        unless value.is_a?(String) && value.valid_encoding?
          raise ArgumentError, "#{name} is set but is not valid text; fix or unset it"
        end

        value.empty? ? nil : value
      end

      def credential(vars)
        return ambient(vars) if vars[AUTH_VAR]
        return client_credentials(vars) if M2M_VARS.any? { |name| vars[name] }
        return BearerToken.new(vars[TOKEN_VAR]) if vars[TOKEN_VAR]

        raise ArgumentError,
              "no Temper credential in the environment: set #{AUTH_VAR}=#{AMBIENT_MODE}, " \
              "the #{M2M_REQUIRED_VARS.join(', ')} set, or #{TOKEN_VAR}"
      end

      def ambient(vars)
        mode = vars[AUTH_VAR]
        raise ArgumentError, unknown_mode(mode) unless mode == AMBIENT_MODE

        claims = ([TOKEN_VAR] + M2M_VARS).select { |name| vars[name] }
        return Ambient.new if claims.empty?

        raise ArgumentError,
              "#{AUTH_VAR}=#{AMBIENT_MODE} says the credential is held outside this process, " \
              "but #{claims.join(', ')} also claims one; unset one of them"
      end

      def unknown_mode(mode)
        shown = MODE_NAME.match?(mode) ? "=#{mode}" : ' (value withheld: it is not shaped like a mode name)'
        "#{AUTH_VAR}#{shown} is not a credential mode; the one value is #{AMBIENT_MODE}"
      end

      def client_credentials(vars)
        missing = M2M_REQUIRED_VARS.reject { |name| vars[name] }
        raise ArgumentError, "a TEMPER_M2M_* machine principal is missing #{missing.join(', ')}" unless missing.empty?
        if vars[TOKEN_VAR]
          raise ArgumentError,
                "both #{TOKEN_VAR} and a TEMPER_M2M_* machine principal are set; unset one of them"
        end

        client_id, client_secret, token_url = vars.values_at(*M2M_REQUIRED_VARS)
        ClientCredentials.new(token_url: token_url, client_id: client_id, client_secret: client_secret,
                              audience: vars[M2M_AUDIENCE_VAR])
      end
    end
    private_constant :EnvReader
  end
end
