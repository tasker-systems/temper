# frozen_string_literal: true

# `Temper` must exist before any generated file is required: every generated
# file opens with the compact form `module Temper::Generated`, which raises
# NameError if `Temper` is not already defined.
module Temper
  # Process-wide settings. Credentials are NOT here -- they are per-call (D12).
  class Configuration
    attr_accessor :base_url, :device_id
    # Whether to accept a plaintext http base URL off the loopback interface,
    # deliberately -- for a private network where TLS terminates elsewhere.
    # Default nil (falsy); see Temper::Validate.require_endpoint.
    attr_accessor :allow_insecure_http
  end

  class << self
    def config
      @config ||= Configuration.new
    end

    def configure
      yield(config)
      config
    end
  end
end

# `module Temper` must exist before anything generated is required: every
# generated file opens with the compact form `module Temper::Generated`.
require 'temper/generated'
require 'temper/compat'
require 'temper/wire_time'
require 'temper/version'
require 'temper/retry_after'
require 'temper/errors'
require 'temper/validate'
require 'temper/credentials'
require 'temper/credentials_from_env'
require 'temper/connection'
require 'temper/act'
require 'temper/refs'
require 'temper/client'
require 'temper/resources'
require 'temper/contexts'
require 'temper/cognitive_maps'
require 'temper/graph'

# The contract this gem was generated against. `rake generate` passes
# openapi.json's info.version to the generator as `gemVersion`, so the generated
# tree already carries it -- we alias it rather than reasserting it, and callers
# never reach into Temper::Generated for it.
Temper::CONTRACT_VERSION = Temper::Generated::VERSION
