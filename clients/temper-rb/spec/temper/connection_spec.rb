# frozen_string_literal: true

require 'stringio'
require 'zlib'

RSpec.describe 'Temper connection' do
  before do
    Temper.reset_connection!
    Temper.configure do |c|
      c.base_url = 'https://api.test'
      c.device_id = nil
    end
  end

  after { Temper.reset_connection! }

  it 'memoizes one ApiClient per process' do
    first = Temper.api_client
    expect(Temper.api_client).to be(first)
  end

  it 'reset_connection! drops the memo so a forked worker builds fresh sockets' do
    first = Temper.api_client
    Temper.reset_connection!
    expect(Temper.api_client).not_to be(first)
  end

  it 'raises when base_url is unset rather than building a useless client' do
    Temper.reset_connection!
    Temper.configure { |c| c.base_url = nil }
    expect { Temper.api_client }.to raise_error(ArgumentError, /base_url/)
  end

  it 'stamps X-Temper-Surface: sdk once, on the client' do
    expect(Temper.api_client.default_headers['X-Temper-Surface']).to eq('sdk')
  end

  # The regression from #446: the net_http_persistent adapter bypasses Net::HTTP's
  # transparent gzip handling, so a `Content-Encoding: gzip` body would reach the
  # deserializer as raw bytes and reads returned nil. faraday-gzip inflates it.
  it 'inflates a gzip-encoded response body instead of returning nil (issue #446)' do
    body = JSON.generate(
      id: 'p1', slug: 'p1', display_name: 'P One',
      created: '2026-07-15T00:00:00Z', updated: '2026-07-15T00:00:00Z',
      is_active: true, entitlements: { system_access: true, is_admin: false }
    )
    gz = StringIO.new
    Zlib::GzipWriter.wrap(gz) { |w| w.write(body) }

    stub_request(:get, 'https://api.test/api/profile')
      .with(headers: { 'Accept-Encoding' => 'gzip,deflate' })
      .to_return(
        status: 200, body: gz.string,
        headers: { 'Content-Type' => 'application/json', 'Content-Encoding' => 'gzip' }
      )

    profile = Temper::Client.new(credentials: Temper::Credentials::BearerToken.new('t')).whoami
    expect(profile&.id).to eq('p1')
  end

  it 'omits the device header when unconfigured' do
    expect(Temper.api_client.default_headers).not_to have_key('X-Temper-Device-Id')
  end

  it 'sends the device header when configured' do
    Temper.reset_connection!
    Temper.configure { |c| c.device_id = 'dev-1' }
    expect(Temper.api_client.default_headers['X-Temper-Device-Id']).to eq('dev-1')
  end

  it 'derives scheme, host, and base_path from base_url' do
    Temper.reset_connection!
    Temper.configure { |c| c.base_url = 'https://api.test:8443/prefix' }
    config = Temper.api_client.config
    expect(config.scheme).to eq('https')
    expect(config.host).to eq('api.test:8443')
    expect(config.base_path).to eq('/prefix')
  end

  it 'omits a default port from the host' do
    expect(Temper.api_client.config.host).to eq('api.test')
  end

  # D11: the generated build_connection sets Faraday.default_adapter BETWEEN
  # configure_middleware and configure_connection. Swapping the adapter in the
  # former is silently overwritten; only the latter wins. A silent fallback to
  # net_http costs a TLS handshake per request and nothing fails.
  it 'installs the persistent adapter, not faraday default' do
    conn = Temper.api_client.send(:build_connection) { nil }
    expect(conn.builder.adapter).to eq(Faraday::Adapter::NetHttpPersistent)
  end

  # This is the whole point of D12: the connection is shared, the TOKEN is not.
  it 'resolves the access token per call, from fiber-local storage' do
    getter = Temper.api_client.config.access_token_getter
    Temper.with_token('tok-a') { expect(getter.call).to eq('tok-a') }
    Temper.with_token('tok-b') { expect(getter.call).to eq('tok-b') }
    expect(getter.call).to be_nil
  end

  it 'never leaks a token into a spawned thread' do
    seen = Queue.new
    Temper.with_token('outer') do
      Thread.new { seen << Temper.current_token }.join
    end
    expect(seen.pop).to be_nil
  end

  it 'restores the previous token after a nested scope' do
    Temper.with_token('outer') do
      Temper.with_token('inner') { nil }
      expect(Temper.current_token).to eq('outer')
    end
  end

  it 'clears the token even when the block raises' do
    expect { Temper.with_token('t') { raise 'boom' } }.to raise_error('boom')
    expect(Temper.current_token).to be_nil
  end

  # A nil token is not a statement that there is no credential -- only Ambient makes
  # that one. Binding it would send a request without the caller's identity on it.
  #
  # The outer-token assertion guards the shape of the refusal, not the binding: a check
  # written inside a method whose ensure restores a `previous` captured AFTER the check
  # would restore nil and clear the enclosing token. Refusing before #bind is entered
  # is what keeps it.
  it 'refuses to bind anything but a non-empty String, and the refusal keeps an enclosing token' do
    Temper.with_token('outer') do
      [nil, '', :tok, 42].each do |bad|
        expect { Temper.with_token(bad) { nil } }.to raise_error(ArgumentError, /token/)
      end
      expect(Temper.current_token).to eq('outer')
    end
  end

  # A generated API reached outside Client#call with nothing bound -- neither a token nor
  # Ambient's marker -- is refused before it is sent. Not sent with an empty bearer, and
  # never sent with no header: an unbound slot is not Ambient, and behind an egress proxy a
  # headerless request would run as the proxy's identity.
  describe 'a generated API called with nothing bound' do
    let(:any_request) { a_request(:any, %r{\Ahttps://api\.test/}) }

    before { stub_request(:any, %r{\Ahttps://api\.test/}).to_return(status: 200, body: '') }

    it 'refuses a bearer operation before any request leaves' do
      expect { Temper::Generated::ProfileApi.new(Temper.api_client).get_profile }
        .to raise_error(ArgumentError, /no token bound.*Temper::Client.*Temper\.with_token/)
      expect { Temper::Generated::GraphApi.new(Temper.api_client).entry }
        .to raise_error(ArgumentError, /no token bound/)
      expect(any_request).not_to have_been_made
    end

    # debug_auth_names: [] keeps the generated ApiClient from asking auth_settings at all, so
    # the request would leave with no header. Only Ambient may send a bearer operation
    # without one.
    it 'refuses a request with no Authorization header even when auth_settings is never asked' do
      expect { Temper::Generated::ProfileApi.new(Temper.api_client).get_profile(debug_auth_names: []) }
        .to raise_error(ArgumentError, /no token bound/)
      expect(any_request).not_to have_been_made
    end

    it "sends a caller's own Authorization header: that request names who it is for" do
      own = { 'Authorization' => 'Bearer own' }
      Temper::Generated::ProfileApi.new(Temper.api_client).get_profile(debug_auth_names: [], header_params: own)

      expect(a_request(:get, 'https://api.test/api/profile').with(headers: { 'Authorization' => 'Bearer own' }))
        .to have_been_made.once
    end

    # The operations an unbound request may reach with no header are exactly those the
    # contract declares without bearer security. A new public endpoint fails here until
    # someone decides it belongs on the list.
    it 'lets through, unbound, exactly the operations openapi.json declares without bearer security' do
      contract = JSON.parse(File.read(CONTRACT_PATH))
      open = contract.fetch('paths').flat_map do |path, operations|
        operations.filter_map do |method, operation|
          next unless operation.is_a?(Hash)

          security = operation.fetch('security', contract.fetch('security', []))
          [method.upcase, path] unless security.any? { |scheme| scheme.key?('bearer_auth') }
        end
      end

      expect(open).not_to be_empty
      expect(Temper.const_get(:UnboundRequest)::UNAUTHENTICATED).to match_array(open)
    end

    it 'still sends an operation that needs no auth, with no Authorization header' do
      Temper::Generated::HealthApi.new(Temper.api_client).health_check

      expect(
        a_request(:get, 'https://api.test/api/health').with { |req| !req.headers.key?('Authorization') }
      ).to have_been_made.once
    end

    it 'still sends health_check under a base_url with a path prefix' do
      Temper.reset_connection!
      Temper.configure { |c| c.base_url = 'https://api.test/prefix' }

      Temper::Generated::HealthApi.new(Temper.api_client).health_check
      expect(a_request(:get, 'https://api.test/prefix/api/health')).to have_been_made.once
    end

    it 'sends the bearer once a token is bound' do
      Temper.with_token('tok-1') { Temper::Generated::ProfileApi.new(Temper.api_client).get_profile }

      expect(a_request(:get, 'https://api.test/api/profile').with(headers: { 'Authorization' => 'Bearer tok-1' }))
        .to have_been_made.once
    end
  end

  it 'never touches the generated singletons' do
    Temper.api_client
    expect(Temper::Generated::Configuration.default.access_token).to be_nil
  end
end
