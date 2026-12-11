# frozen_string_literal: true

require 'faraday'
require 'faraday/gzip'
require 'faraday/net_http_persistent'
require 'uri'

module Temper
  # Thread.current[] is FIBER-local in Ruby (Thread#thread_variable_get is the
  # thread-local one). Fiber[] would read better but arrived in 3.2, and the
  # gem's floor is 3.1.
  TOKEN_KEY = :temper_access_token
  private_constant :TOKEN_KEY

  # What an Ambient call binds in the token slot: "no token, on purpose".
  #
  # Not nil. A nil in the slot is what a strategy whose #token returned nothing, a mint
  # that answered a null access_token, or a call with nothing bound at all would leave
  # there, and behind an egress proxy each of those would run as the proxy's identity if
  # nil meant "send no header". Only Ambient may mean that, so it gets a value nothing
  # else can produce: a private object, bound through a private path.
  module AmbientBinding
    MARKER = Object.new.freeze

    def self.bound? = Thread.current[TOKEN_KEY].equal?(MARKER)

    # Neither a token nor the marker: nothing said who this request is for.
    def self.unbound? = Thread.current[TOKEN_KEY].nil?
  end
  private_constant :AmbientBinding

  # The generated Configuration, with two changes to how an operation that needs
  # bearer_auth is authenticated: under the Ambient binding it sends no Authorization
  # header, and with nothing bound it is refused before it is sent.
  #
  # The generated #auth_settings always answers bearer_auth, with
  # "Bearer #{access_token_with_refresh}" as its value, so an absent token still puts an
  # `Authorization: Bearer` header on the wire. An Ambient call must send none: an egress
  # proxy attaches the real one, and a header this process sent would claim an identity
  # it does not hold. The generated ApiClient skips an auth name its configuration does
  # not answer (`next unless auth_setting`), so dropping the entry is all it takes -- and
  # the generated files stay as the generator wrote them.
  #
  # An unbound slot is the generated API reached outside Client#call and outside
  # Temper.with_token. The generated code would send "Bearer " with an empty token, and
  # sending no header instead would treat it as Ambient, which only Ambient may mean. So
  # it raises ArgumentError -- the class with_token and a token-less strategy already
  # raise -- before the request is built: the caller left out an argument the request
  # needs, the server has not answered, and a Temper::Error would claim it had. The
  # generated ApiClient asks for auth_settings only for an operation that names an auth
  # scheme, so health_check, which names none, still sends.
  #
  # This is the second layer. AmbientRequest below deletes any Authorization header on
  # the way out under the same binding, a caller-supplied one included, so it would catch
  # this header too; dropping it here keeps the request ApiClient builds honest on its own,
  # and keeps either layer from being the only thing standing.
  class TokenScopedConfiguration < Generated::Configuration
    NO_TOKEN_BOUND = 'no token bound: use Temper::Client, or wrap the call in Temper.with_token'

    def auth_settings
      raise ArgumentError, NO_TOKEN_BOUND if AmbientBinding.unbound?

      settings = super
      return settings unless AmbientBinding.bound?

      settings.except('bearer_auth')
    end
  end

  # Under the Ambient binding, no Authorization header leaves the process, including one
  # the caller passed in header_params. A request carrying its own is not ambient: it
  # claims an identity in place of the one the proxy attaches. Faraday's header hash is
  # case-insensitive, so one delete covers every spelling.
  class AmbientRequest < Faraday::Middleware
    def on_request(env)
      env.request_headers.delete('Authorization') if AmbientBinding.bound?
    end
  end
  private_constant :AmbientRequest

  # With nothing bound, no request leaves without an Authorization header unless the API
  # declares its operation unauthenticated. TokenScopedConfiguration refuses a bearer
  # operation when the generated ApiClient asks it for auth_settings; this catches the
  # request that never asks -- one made with debug_auth_names: [] -- on the way out, so an
  # unbound call is never sent headerless as if it were Ambient. A request carrying its
  # own header names who it is for, and goes. The raise happens before the adapter runs.
  class UnboundRequest < Faraday::Middleware
    # [method, path] for each operation openapi.json declares without bearer security.
    # spec/temper/connection_spec.rb fails when the contract and this list disagree.
    UNAUTHENTICATED = [%w[GET /api/health]].freeze

    def initialize(app, options = {})
      super
      base_path = options.fetch(:base_path, '')
      @unauthenticated = UNAUTHENTICATED.map { |method, path| [method, "#{base_path}#{path}"] }
    end

    def on_request(env)
      return unless AmbientBinding.unbound?
      return if env.request_headers.key?('Authorization')
      return if @unauthenticated.include?([env.method.to_s.upcase, env.url.path])

      raise ArgumentError, TokenScopedConfiguration::NO_TOKEN_BOUND
    end
  end
  private_constant :UnboundRequest

  class << self
    # One ApiClient per process => one Faraday connection => one
    # net-http-persistent per-thread pool.
    #
    # A fresh Configuration + ApiClient per request is the obvious fix for the
    # generated singletons' single shared access_token, and it is a trap: fresh
    # client, fresh connection, TLS handshake per request. Instead the connection
    # is process-global and the TOKEN is call-scoped, via access_token_getter.
    def api_client
      connection_mutex.synchronize { @api_client ||= build_api_client }
    end

    # Call from Puma's on_worker_boot and from Sidekiq.configure_server, so a
    # forked worker never inherits its parent's sockets.
    def reset_connection!
      connection_mutex.synchronize { @api_client = nil }
      nil
    end

    # The token the current fiber will authenticate with; nil when none is bound, and
    # under an Ambient call.
    def current_token
      token = Thread.current[TOKEN_KEY]
      token.equal?(AmbientBinding::MARKER) ? nil : token
    end

    # Refuses anything but a non-empty String, as temper-py's with_token does: nothing
    # else is a token, and binding it would send a request without the caller's identity
    # on it. "No token" is Ambient's to say.
    def with_token(token, &)
      raise ArgumentError, 'token must be a non-empty String' unless token.is_a?(String) && !token.empty?

      bind(token, &)
    end

    private

    # Client's path for an Ambient call. Private, so the marker cannot be bound from
    # outside the gem.
    def with_ambient_binding(&) = bind(AmbientBinding::MARKER, &)

    def bind(value)
      previous = Thread.current[TOKEN_KEY]
      Thread.current[TOKEN_KEY] = value
      yield
    ensure
      Thread.current[TOKEN_KEY] = previous
    end

    def connection_mutex
      @connection_mutex ||= Mutex.new
    end

    def build_api_client
      generated = build_generated_config
      Generated::ApiClient.new(generated).tap do |client|
        client.default_headers['X-Temper-Surface'] = 'sdk'
        client.default_headers['X-Temper-Device-Id'] = config.device_id if config.device_id
      end
    end

    def build_generated_config
      TokenScopedConfiguration.new.tap do |c|
        apply_endpoint(c, base_uri)
        c.access_token_getter = -> { Temper.current_token }
        configure_faraday(c)
      end
    end

    def base_uri
      raise ArgumentError, 'Temper.config.base_url is not set' if config.base_url.nil?

      # Every request puts the bearer token on this URL, so the scheme is
      # checked where the client is built, not per request. The opt-in is
      # configuration here (not a kwarg) because the gem's URL is process-wide.
      Validate.require_endpoint(config.base_url, name: 'base_url',
                                                 allow_insecure_http: config.allow_insecure_http)
    end

    def apply_endpoint(generated_config, base)
      generated_config.scheme = base.scheme
      generated_config.host = host_with_port(base)
      generated_config.base_path = base.path
    end

    # `configure_faraday_connection` REGISTERS the block; `configure_connection` is
    # the invoker the generated ApiClient calls with the connection.
    #
    # It runs AFTER build_connection sets conn.adapter(Faraday.default_adapter), so
    # setting the adapter here replaces it. An adapter set via `configure_middleware`
    # runs BEFORE, and would be silently overwritten by the default -- costing a TLS
    # handshake per request while nothing fails.
    #
    # `conn.request :gzip` installs faraday-gzip's decompression middleware. It sets
    # Accept-Encoding: gzip,deflate and inflates the response in Faraday's
    # on_complete -- OUTSIDE Net::HTTP. That is the whole point: the
    # net_http_persistent adapter bypasses Net::HTTP's transparent gzip handling, so
    # without this a `Content-Encoding: gzip` body reaches the deserializer as raw
    # compressed bytes and every read returns nil (issue #446). Order is irrelevant
    # -- Faraday keeps the adapter last regardless of call order -- but registering
    # the request middleware before the adapter reads in stack order.
    def configure_faraday(generated_config)
      generated_config.configure_faraday_connection do |conn|
        conn.request :gzip
        conn.use AmbientRequest
        conn.use UnboundRequest, base_path: generated_config.base_path
        conn.adapter :net_http_persistent, pool_size: 5
      end
    end

    def host_with_port(base)
      return base.host if base.port.nil? || base.port == base.default_port

      "#{base.host}:#{base.port}"
    end
  end
end
