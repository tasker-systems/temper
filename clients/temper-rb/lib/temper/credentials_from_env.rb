# frozen_string_literal: true

require 'uri'

module Temper
  # The one file in the gem that reads an environment, and only when a caller asks:
  # Temper::Credentials.from_env. Kept apart from the credential types so the source audit
  # that keeps the rest of the gem off the environment can name this file exactly.
  module Credentials
    # What Credentials.from_env resolved: the credential, and TEMPER_DEVICE_ID or nil.
    # Frozen. Renders (inspect, pp, JSON, YAML) through the credential's own rendering, which
    # withholds its secrets.
    EnvCredentials = Struct.new(:credentials, :device_id, keyword_init: true) do
      # The helper never returns a null credential, so the type cannot hold one either.
      def initialize(credentials:, device_id: nil)
        raise ArgumentError, 'credentials must not be nil' if credentials.nil?

        super
        freeze
      end

      def inspect = "#<#{self.class.name} credentials=#{credentials.inspect} device_id=#{device_id.inspect}>"
      alias_method :to_s, :inspect
      def pretty_print(printer) = printer.text(inspect)
      def as_json(*) = { 'credentials' => credentials.as_json, 'device_id' => device_id }
      def to_json(*args) = as_json.to_json(*args)

      def encode_with(coder)
        coder['credentials'] = credentials
        coder['device_id'] = device_id
      end
    end

    AUTH_VAR = 'TEMPER_AUTH'
    TOKEN_VAR = 'TEMPER_TOKEN'
    DEVICE_ID_VAR = 'TEMPER_DEVICE_ID'
    M2M_REQUIRED_VARS = %w[TEMPER_M2M_CLIENT_ID TEMPER_M2M_CLIENT_SECRET TEMPER_M2M_TOKEN_URL].freeze
    M2M_TOKEN_URL_VAR = 'TEMPER_M2M_TOKEN_URL'
    M2M_AUDIENCE_VAR = 'TEMPER_M2M_AUDIENCE'
    M2M_VARS = (M2M_REQUIRED_VARS + [M2M_AUDIENCE_VAR]).freeze
    ENV_VARS = ([AUTH_VAR, TOKEN_VAR, DEVICE_ID_VAR] + M2M_VARS).freeze
    AMBIENT_MODE = 'ambient'
    # The CLI's `looks_like_a_mode_name`: short and identifier-shaped is safe to echo.
    # Anything else may be a secret pasted into the wrong variable.
    MODE_NAME = /\A[a-z0-9_-]{1,32}\z/
    # The helper's own vocabulary, not part of the gem's surface: 0.6.8 may reshape it.
    private_constant :AUTH_VAR, :TOKEN_VAR, :DEVICE_ID_VAR, :M2M_REQUIRED_VARS, :M2M_TOKEN_URL_VAR,
                     :M2M_AUDIENCE_VAR, :M2M_VARS, :ENV_VARS, :AMBIENT_MODE, :MODE_NAME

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
      # unset, as the CLI's `read_env_var` does: it is set, just unreadable. The bytes are
      # checked as UTF-8 whatever the string's tag says: under the C locale, or with none,
      # Ruby tags ENV values BINARY, which every byte sequence satisfies.
      def read(env, name)
        value = env[name]
        return nil if value.nil?

        text = value.is_a?(String) ? value.dup.force_encoding(Encoding::UTF_8) : nil
        raise ArgumentError, "#{name} is set but is not valid text; fix or unset it" unless text&.valid_encoding?

        text.empty? ? nil : text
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
        ClientCredentials.new(token_url: usable_token_url(token_url), client_id: client_id,
                              client_secret: client_secret, audience: vars[M2M_AUDIENCE_VAR])
      end

      # The endpoint check ClientCredentials would run, done first so a refusal names the
      # variable rather than the constructor's keyword. Plaintext http off loopback is refused
      # here with no opt-out: from_env takes no allow_insecure_http, so a caller who means it
      # builds ClientCredentials directly. The other three fields are already non-empty
      # Strings, which is all the constructor asks of them.
      def usable_token_url(token_url)
        refuse_userinfo(token_url)
        uri = Validate.require_endpoint(token_url, name: M2M_TOKEN_URL_VAR, allow_insecure_http: true)
        return token_url unless uri.scheme == 'http' && !Validate.loopback?(uri.host)

        raise ArgumentError,
              "#{M2M_TOKEN_URL_VAR} must be an https URL (or http to a loopback host): the client_secret " \
              'is sent to it; to accept plaintext http deliberately, construct ClientCredentials directly'
      end

      # Checked before the shared endpoint check, whose wording points at the constructor: a
      # from_env caller's id and secret live in their own variables. A URL that does not parse
      # is left to the endpoint check, which refuses it without echoing it.
      def refuse_userinfo(token_url)
        uri = begin
          URI.parse(token_url)
        rescue URI::Error
          nil
        end
        return unless uri&.userinfo

        raise ArgumentError,
              "#{M2M_TOKEN_URL_VAR} must not carry userinfo (user:password@); the client id and secret belong in " \
              "#{M2M_REQUIRED_VARS[0]} and #{M2M_REQUIRED_VARS[1]}"
      end
    end
    private_constant :EnvReader
  end
end
