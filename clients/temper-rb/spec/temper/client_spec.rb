# frozen_string_literal: true

RSpec.describe Temper::Client do
  before do
    Temper.reset_connection!
    Temper.configure { |c| c.base_url = 'https://api.test' }
  end

  after { Temper.reset_connection! }

  let(:bearer) { Temper::Credentials::BearerToken.new('tok-1') }
  # Backoff is injected so the retry specs do not actually sleep.
  let(:no_sleep) { ->(_attempt) {} }

  def client(credentials: bearer)
    described_class.new(credentials: credentials, backoff: no_sleep)
  end

  def m2m_credentials
    Temper::Credentials::ClientCredentials.new(
      token_url: 'https://auth.test/token', client_id: 'c', client_secret: 's', audience: 'a'
    )
  end

  def json(body) = { status: 200, body: body, headers: { 'Content-Type' => 'application/json' } }

  # whoami deserializes into ProfileWithEntitlements, whose flattened Profile
  # fields (id, slug, display_name, created, updated, is_active) and entitlements
  # are all required. A minimal `{"id":"p1"}` body only ever sufficed while
  # get_profile lacked a response schema and returned nil (issue #446).
  def profile_body
    JSON.generate(
      id: 'p1', slug: 'p1', display_name: 'P One',
      created: '2026-07-15T00:00:00Z', updated: '2026-07-15T00:00:00Z',
      is_active: true,
      entitlements: { system_access: true, is_admin: false }
    )
  end

  it 'scopes the credential token around the call and stamps the surface header' do
    stub_request(:get, 'https://api.test/api/profile')
      .with(headers: { 'Authorization' => 'Bearer tok-1', 'X-Temper-Surface' => 'sdk' })
      .to_return(json(profile_body))

    client.whoami
    expect(a_request(:get, 'https://api.test/api/profile')).to have_been_made.once
  end

  it 'clears the fiber-local token after the call' do
    stub_request(:get, 'https://api.test/api/profile').to_return(json(profile_body))
    client.whoami
    expect(Temper.current_token).to be_nil
  end

  it 'clears the fiber-local token even when the call raises' do
    stub_request(:get, 'https://api.test/api/profile').to_return(status: 404, body: '{}')
    expect { client.whoami }.to raise_error(Temper::NotFound)
    expect(Temper.current_token).to be_nil
  end

  it 'translates a 403 SYSTEM_ACCESS_REQUIRED into the named exception' do
    stub_request(:get, 'https://api.test/api/profile').to_return(
      status: 403,
      body: JSON.generate(error: { code: 'SYSTEM_ACCESS_REQUIRED', message: 'grant the agent cogmap write' })
    )
    expect { client.whoami }
      .to raise_error(Temper::SystemAccessRequired, /grant the agent cogmap write/)
  end

  it 'raises Unauthorized immediately for a BearerToken on 401 -- it cannot refresh' do
    stub_request(:get, 'https://api.test/api/profile').to_return(status: 401, body: '{}')
    expect { client.whoami }.to raise_error(Temper::Unauthorized)
    expect(a_request(:get, 'https://api.test/api/profile')).to have_been_made.once
  end

  # Refresh-ahead-of-expiry is not enough: a Sidekiq job holding a token across a
  # long unit of work outlives it and takes a 401 nothing recovers.
  it 're-mints once and retries when ClientCredentials takes a 401 mid-job' do
    stub_request(:post, 'https://auth.test/token')
      .to_return(json(JSON.generate(access_token: 'tok-a', expires_in: 3600)))
      .then.to_return(json(JSON.generate(access_token: 'tok-b', expires_in: 3600)))

    stub_request(:get, 'https://api.test/api/profile')
      .with(headers: { 'Authorization' => 'Bearer tok-a' })
      .to_return(status: 401, body: '{}')
    stub_request(:get, 'https://api.test/api/profile')
      .with(headers: { 'Authorization' => 'Bearer tok-b' })
      .to_return(json(profile_body))

    expect { client(credentials: m2m_credentials).whoami }.not_to raise_error
    expect(a_request(:post, 'https://auth.test/token')).to have_been_made.twice
  end

  it 'gives up after a single re-mint, rather than looping' do
    stub_request(:post, 'https://auth.test/token')
      .to_return(json(JSON.generate(access_token: 'tok-a', expires_in: 3600)))
    stub_request(:get, 'https://api.test/api/profile').to_return(status: 401, body: '{}')

    expect { client(credentials: m2m_credentials).whoami }.to raise_error(Temper::Unauthorized)
    expect(a_request(:get, 'https://api.test/api/profile')).to have_been_made.twice
  end

  it 'retries an idempotent read on 5xx, three attempts' do
    stub_request(:get, 'https://api.test/api/profile')
      .to_return({ status: 503, body: 'down' }, { status: 503, body: 'down' }, json(profile_body))

    expect { client.whoami }.not_to raise_error
    expect(a_request(:get, 'https://api.test/api/profile')).to have_been_made.times(3)
  end

  it 'raises ServerError after exhausting read retries' do
    stub_request(:get, 'https://api.test/api/profile').to_return(status: 503, body: 'down')
    expect { client.whoami }.to raise_error(Temper::ServerError)
    expect(a_request(:get, 'https://api.test/api/profile')).to have_been_made.times(3)
  end

  # Re-sent inside the server's Retry-After, a read meets the same refusal; the caller gets the
  # wait instead, and decides.
  it 'raises a 429 on a read after one request, carrying its Retry-After, with no backoff' do
    stub_request(:get, 'https://api.test/api/profile')
      .to_return(status: 429,
                 body: JSON.generate(error: { code: 'TOO_MANY_REQUESTS', message: 'budget spent' }),
                 headers: { 'Content-Type' => 'application/json', 'Retry-After' => '7' })
    waits = []
    c = described_class.new(credentials: bearer, backoff: ->(n) { waits << n })

    expect { c.whoami }.to raise_error(Temper::RateLimited) { |e| expect(e.retry_after).to eq(7) }
    expect(a_request(:get, 'https://api.test/api/profile')).to have_been_made.once
    expect(waits).to be_empty
  end

  it 'does not retry a permanent error on a read' do
    stub_request(:get, 'https://api.test/api/profile').to_return(status: 404, body: '{}')
    expect { client.whoami }.to raise_error(Temper::NotFound)
    expect(a_request(:get, 'https://api.test/api/profile')).to have_been_made.once
  end

  # Same rule as the Rust client's should_retry: safe methods only.
  it 'never auto-retries a write, even on 503' do
    stub_request(:post, 'https://api.test/api/facets').to_return(status: 503, body: 'down')

    expect do
      client.call { |api| api.call_api(:POST, '/api/facets', header_params: {}, body: '{}') }
    end.to raise_error(Temper::ServerError)
    expect(a_request(:post, 'https://api.test/api/facets')).to have_been_made.once
  end

  it 'backs off between read retries' do
    stub_request(:get, 'https://api.test/api/profile').to_return(status: 503, body: 'down')
    attempts = []
    c = described_class.new(credentials: bearer, backoff: ->(n) { attempts << n })
    expect { c.whoami }.to raise_error(Temper::ServerError)
    expect(attempts).to eq([1, 2])
  end

  # An ambient credential is held outside the process: an egress proxy attaches it in
  # transit. The gem's side of that is to send no Authorization header at all -- not an
  # empty one -- and to hand a 401 back as the server's answer.
  describe 'with an Ambient credential' do
    let(:ambient) { Temper::Credentials::Ambient.new }

    def without_authorization = ->(req) { !req.headers.key?('Authorization') }

    it 'sends no Authorization header, not even an empty Bearer' do
      stub_request(:get, 'https://api.test/api/profile')
        .with(headers: { 'X-Temper-Surface' => 'sdk' }, &without_authorization)
        .to_return(json(profile_body))

      client(credentials: ambient).whoami
      expect(a_request(:get, 'https://api.test/api/profile')).to have_been_made.once
    end

    it 'does not leak an enclosing with_token into the call' do
      stub_request(:get, 'https://api.test/api/profile')
        .with(&without_authorization)
        .to_return(json(profile_body))

      Temper.with_token('outer') do
        client(credentials: ambient).whoami
        expect(Temper.current_token).to eq('outer')
      end
    end

    it "surfaces a 401 as the server's answer, after one request" do
      stub_request(:get, 'https://api.test/api/profile').to_return(
        status: 401, body: JSON.generate(error: { message: 'the proxy attached nothing' })
      )

      expect { client(credentials: ambient).whoami }
        .to raise_error(Temper::Unauthorized, 'the proxy attached nothing')
      expect(a_request(:get, 'https://api.test/api/profile')).to have_been_made.once
    end

    # The fixture's rule: a request that leaves carrying its own Authorization header is
    # not ambient. Header names are case-insensitive on the wire, so both spellings go.
    it 'strips an Authorization header the caller supplied, in any case' do
      stub_request(:get, 'https://api.test/api/profile')
        .with(&without_authorization)
        .to_return(json(profile_body))

      %w[Authorization authorization].each do |name|
        client(credentials: ambient).call(idempotent: true) do |api|
          Temper::Generated::ProfileApi.new(api).get_profile(header_params: { name => 'Bearer smuggled' })
        end
      end
      expect(a_request(:get, 'https://api.test/api/profile')).to have_been_made.twice
    end

    # The marker is how the connection knows the call is Ambient; it is not a token, and
    # nothing reading the slot through the public API may see it as one.
    it 'reports no token inside the call' do
      stub_request(:get, 'https://api.test/api/profile').to_return(json(profile_body))
      seen = :unread

      client(credentials: ambient).call(idempotent: true) do |api|
        seen = Temper.current_token
        Temper::Generated::ProfileApi.new(api).get_profile
      end
      expect(seen).to be_nil
    end

    it 'is not a credential: it has no token to hand over' do
      expect(ambient).not_to respond_to(:token)
      expect(ambient).not_to respond_to(:refresh!)
    end

    # The cross-language contract: tests/contracts/ambient-request.json.
    it 'matches the shared ambient wire contract' do
      contract = JSON.parse(File.read(File.expand_path('../../../../tests/contracts/ambient-request.json',
                                                       __dir__)))
      stub_request(:get, 'https://api.test/api/profile').to_return(
        status: 401, body: JSON.generate(error: { message: 'no credential attached' })
      )

      expect { client(credentials: ambient).whoami }.to raise_error(Temper::Unauthorized)

      expect(
        a_request(:get, 'https://api.test/api/profile').with do |req|
          sent = req.headers.transform_keys(&:downcase)
          contract.fetch('absent_request_headers').none? { |name| sent.key?(name) } &&
            contract.fetch('required_request_headers').all? { |name, value| sent[name] == value }
        end
      ).to have_been_made.times(contract.fetch('on_401').fetch('requests_sent'))
    end
  end

  # Only Ambient may mean "no token". Anything else that arrives without one failed to
  # authenticate, and behind an egress proxy a request that left with no header would
  # run as the proxy's identity.
  describe 'a missing token from anything but Ambient' do
    it 'refuses a strategy whose #token returns nil, before any request' do
      nil_token = Class.new do
        def token = nil
        def refresh! = nil
      end.new
      stub_request(:get, 'https://api.test/api/profile').to_return(json(profile_body))

      expect { client(credentials: nil_token).whoami }.to raise_error(ArgumentError, /token/)
      expect(a_request(:get, 'https://api.test/api/profile')).not_to have_been_made
    end

    it 'refuses a mint that answers a null access_token, before any request' do
      stub_request(:post, 'https://auth.test/token')
        .to_return(json('{"access_token":null,"expires_in":3600}'))
      stub_request(:get, 'https://api.test/api/profile').to_return(json(profile_body))

      expect { client(credentials: m2m_credentials).whoami }
        .to raise_error(Temper::Unauthorized, /access_token/)
      expect(a_request(:get, 'https://api.test/api/profile')).not_to have_been_made
    end
  end

  # The gem never reads TEMPER_AUTH: choosing a credential is the caller's job.
  it 'ignores TEMPER_AUTH=ambient in the environment: a BearerToken still sends its bearer' do
    previous = ENV.fetch('TEMPER_AUTH', nil)
    ENV['TEMPER_AUTH'] = 'ambient'
    stub_request(:get, 'https://api.test/api/profile')
      .with(headers: { 'Authorization' => 'Bearer tok-1' })
      .to_return(json(profile_body))

    client.whoami
    expect(a_request(:get, 'https://api.test/api/profile')).to have_been_made.once
  ensure
    ENV['TEMPER_AUTH'] = previous
  end

  # A strategy that cannot mint gets the server's 401 back untouched, as temper-py and
  # temper-ts do. Asking it to refresh would replace temper's answer -- the body a human is
  # trying to read -- with a message about the client's own plumbing.
  describe 'a credential that cannot refresh' do
    it "gets the server's own 401 back from a BearerToken" do
      stub_request(:get, 'https://api.test/api/profile').to_return(
        status: 401, body: JSON.generate(error: { message: 'the servers own words' })
      )

      expect { client.whoami }.to raise_error(Temper::Unauthorized, 'the servers own words')
      expect(a_request(:get, 'https://api.test/api/profile')).to have_been_made.once
    end

    it 'is never asked to refresh' do
      cannot = Class.new do
        def token = 'tok-1'
        def can_refresh? = false
        def refresh! = raise('refresh! must not be called on a credential that cannot refresh')
      end.new
      stub_request(:get, 'https://api.test/api/profile').to_return(status: 401, body: '{}')

      expect { client(credentials: cannot).whoami }.to raise_error(Temper::Unauthorized)
    end

    # A caller's own strategy written before #can_refresh? existed keeps the old contract:
    # it is asked.
    it 'still asks a strategy with no #can_refresh? to refresh, once' do
      older = Class.new do
        attr_reader :refreshes

        def initialize = @refreshes = 0
        def token = "tok-#{@refreshes}"
        def refresh! = @refreshes += 1
      end.new
      stub_request(:get, 'https://api.test/api/profile')
        .to_return({ status: 401, body: '{}' }, json(profile_body))

      client(credentials: older).whoami
      expect(older.refreshes).to eq(1)
      expect(a_request(:get, 'https://api.test/api/profile')).to have_been_made.twice
    end
  end
end
