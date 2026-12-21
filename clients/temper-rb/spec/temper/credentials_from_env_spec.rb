# frozen_string_literal: true

# The headless credential contract (#1563, #1564), read from an explicit mapping.
#
# Every example but the last passes its own Hash: none reads or writes the process
# environment, so a variable set on the machine running the suite cannot decide a case.
RSpec.describe Temper::Credentials, '.from_env' do
  # Shaped like a credential, so a message or inspect that leaks it is caught.
  let(:secret) { 'Q7xZp2Lw9Rv4Nt8Ks3Hd6Yf1-fake-secret' }
  let(:token) { 'eyJhbGciOiJSUzI1NiJ9.payload.sig' }
  let(:token_url) { 'https://auth.test/oauth/token' }

  let(:m2m) do
    {
      'TEMPER_M2M_CLIENT_ID' => 'tmpr_abc',
      'TEMPER_M2M_CLIENT_SECRET' => secret,
      'TEMPER_M2M_TOKEN_URL' => token_url
    }
  end

  def resolve(env) = described_class.from_env(env)

  # The refusal, with the assertion every refusal owes: no secret in what a log would print.
  def refusal(env, *withheld)
    error = nil
    expect { resolve(env) }.to raise_error(ArgumentError) { |e| error = e }
    withheld.each { |value| expect_withheld(error, value) }
    error
  end

  def expect_withheld(error, value)
    expect(error.message).not_to include(value)
    expect(error.inspect).not_to include(value)
    expect(error.full_message).not_to include(value)
  end

  describe 'TEMPER_AUTH' do
    it 'resolves ambient to Ambient' do
      result = resolve('TEMPER_AUTH' => 'ambient')
      expect(result.credentials).to be_a(Temper::Credentials::Ambient)
      expect(result.device_id).to be_nil
    end

    it 'refuses ambient beside a TEMPER_TOKEN, two custody claims, without echoing the token' do
      error = refusal({ 'TEMPER_AUTH' => 'ambient', 'TEMPER_TOKEN' => token }, token)
      expect(error.message).to include('TEMPER_TOKEN')
    end

    %w[TEMPER_M2M_CLIENT_ID TEMPER_M2M_CLIENT_SECRET TEMPER_M2M_TOKEN_URL TEMPER_M2M_AUDIENCE].each do |var|
      it "refuses ambient beside #{var}, two custody claims, without echoing its value" do
        error = refusal({ 'TEMPER_AUTH' => 'ambient', var => secret }, secret)
        expect(error.message).to include(var)
      end
    end

    it 'refuses an unknown mode-shaped value and echoes it' do
      error = refusal('TEMPER_AUTH' => 'ambeint')
      expect(error.message).to include('ambeint')
      expect(error.message).to include('ambient')
    end

    it 'echoes a mode-shaped value of exactly 32 characters' do
      mode = "a#{'b' * 31}"
      expect(refusal('TEMPER_AUTH' => mode).message).to include(mode)
    end

    it 'withholds a 33-character value, which is past the mode-name length' do
      long = 'c' * 33
      expect(refusal({ 'TEMPER_AUTH' => long }, long).message).to include('withheld')
    end

    it 'withholds a secret-shaped value from the message and inspect' do
      error = refusal({ 'TEMPER_AUTH' => secret }, secret)
      expect(error.message).to include('TEMPER_AUTH')
    end

    # `^...$` would match the first line alone and echo the whole value, secret included.
    it 'withholds a value whose first line is mode-shaped but which carries a second line' do
      multi = "ambeint\n#{secret}"
      expect(refusal({ 'TEMPER_AUTH' => multi }, secret).message).to include('withheld')
    end

    it 'withholds an uppercase value, which is not mode-shaped' do
      expect(refusal({ 'TEMPER_AUTH' => 'Ambient' }, 'Ambient').message).to include('withheld')
    end

    it 'checks the TEMPER_AUTH rule before the machine set: a typo beside M2M is still refused' do
      expect(refusal(m2m.merge('TEMPER_AUTH' => 'm2m')).message).to include('TEMPER_AUTH=m2m is not a credential mode')
    end
  end

  describe 'the TEMPER_M2M_* machine set' do
    it 'resolves the full set without an audience to ClientCredentials with none' do
      result = resolve(m2m)
      creds = result.credentials
      expect(creds).to be_a(Temper::Credentials::ClientCredentials)
      expect(creds.instance_variable_get(:@token_url)).to eq(token_url)
      expect(creds.instance_variable_get(:@client_id)).to eq('tmpr_abc')
      expect(creds.instance_variable_get(:@client_secret)).to eq(secret)
      expect(creds.instance_variable_get(:@audience)).to be_nil
    end

    it 'resolves the full set with an audience to ClientCredentials carrying it' do
      creds = resolve(m2m.merge('TEMPER_M2M_AUDIENCE' => 'https://api.test')).credentials
      expect(creds).to be_a(Temper::Credentials::ClientCredentials)
      expect(creds.instance_variable_get(:@audience)).to eq('https://api.test')
    end

    it 'treats an empty TEMPER_M2M_AUDIENCE as no audience, never an empty string' do
      creds = resolve(m2m.merge('TEMPER_M2M_AUDIENCE' => '')).credentials
      expect(creds.instance_variable_get(:@audience)).to be_nil
    end

    %w[TEMPER_M2M_CLIENT_ID TEMPER_M2M_CLIENT_SECRET TEMPER_M2M_TOKEN_URL].each do |missing|
      it "refuses the set without #{missing}, naming it and only it, never the secret" do
        present = m2m.except(missing)
        error = refusal(present, secret)
        expect(error.message).to include(missing)
        present.each_key { |name| expect(error.message).not_to include(name) }
      end
    end

    it 'names every missing variable when only the audience is set' do
      error = refusal({ 'TEMPER_M2M_AUDIENCE' => 'https://api.test' }, 'https://api.test')
      %w[TEMPER_M2M_CLIENT_ID TEMPER_M2M_CLIENT_SECRET TEMPER_M2M_TOKEN_URL].each do |name|
        expect(error.message).to include(name)
      end
    end

    it 'counts an empty variable as missing' do
      error = refusal(m2m.merge('TEMPER_M2M_CLIENT_SECRET' => ''))
      expect(error.message).to include('TEMPER_M2M_CLIENT_SECRET')
    end

    # The token URL's own refusals come from the endpoint check ClientCredentials runs. Through
    # from_env they name the variable, not the constructor's keyword, and never offer the
    # allow_insecure_http keyword, which from_env does not take.
    {
      'whitespace' => ->(s) { "https://auth.test/oauth/token #{s}" },
      'an unparseable URL' => ->(s) { "https://[#{s}" },
      'a scheme other than http(s)' => ->(s) { "ftp://auth.test/#{s}" },
      'userinfo' => ->(s) { "https://id:#{s}@auth.test/oauth/token" },
      'a query' => ->(s) { "https://auth.test/oauth/token?k=#{s}" },
      'plaintext http off loopback' => ->(s) { "http://auth-#{s.downcase}.internal/oauth/token" }
    }.each do |what, url_with|
      it "refuses a TEMPER_M2M_TOKEN_URL with #{what}, naming the variable, never the value" do
        url = url_with.call(secret)
        error = refusal(m2m.merge('TEMPER_M2M_TOKEN_URL' => url), url, secret, secret.downcase)
        expect(error.message).to start_with('TEMPER_M2M_TOKEN_URL ')
        expect(error.message).not_to match(/\btoken_url\b|allow_insecure_http/)
      end
    end

    # The same sentence the temper-py and temper-ts helpers use: it points at the variables a
    # from_env caller actually sets, not at the constructor.
    it 'says userinfo in TEMPER_M2M_TOKEN_URL belongs in the client id and secret variables' do
      url = "https://id:#{secret}@auth.test/oauth/token"
      error = refusal(m2m.merge('TEMPER_M2M_TOKEN_URL' => url), url, secret)
      expect(error.message).to eq('TEMPER_M2M_TOKEN_URL must not carry userinfo (user:password@); the client id ' \
                                  'and secret belong in TEMPER_M2M_CLIENT_ID and TEMPER_M2M_CLIENT_SECRET')
    end

    it 'says an http token URL must be https or loopback' do
      error = refusal(m2m.merge('TEMPER_M2M_TOKEN_URL' => 'http://auth.internal/oauth/token'))
      expect(error.message).to include('TEMPER_M2M_TOKEN_URL must be an https URL (or http to a loopback host)')
    end

    it 'accepts plaintext http to a loopback host' do
      url = 'http://localhost:8080/oauth/token'
      creds = resolve(m2m.merge('TEMPER_M2M_TOKEN_URL' => url)).credentials
      expect(creds.instance_variable_get(:@token_url)).to eq(url)
    end

    it 'refuses the full set beside a TEMPER_TOKEN, two custody claims, echoing neither' do
      error = refusal(m2m.merge('TEMPER_TOKEN' => token), secret, token)
      expect(error.message).to include('TEMPER_TOKEN')
    end
  end

  describe 'TEMPER_TOKEN' do
    it 'resolves a token alone to BearerToken' do
      result = resolve('TEMPER_TOKEN' => token)
      expect(result.credentials).to be_a(Temper::Credentials::BearerToken)
      expect(result.credentials.token).to eq(token)
    end
  end

  describe 'nothing set' do
    it 'raises rather than returning a null credential' do
      error = refusal({})
      expect(error.message).to include('no Temper credential in the environment')
    end

    it 'treats every variable set but empty the same as nothing set' do
      all_empty = %w[TEMPER_AUTH TEMPER_TOKEN TEMPER_DEVICE_ID TEMPER_M2M_CLIENT_ID TEMPER_M2M_CLIENT_SECRET
                     TEMPER_M2M_TOKEN_URL TEMPER_M2M_AUDIENCE].to_h { |name| [name, ''] }
      expect(refusal(all_empty).message).to eq(refusal({}).message)
    end
  end

  describe 'TEMPER_DEVICE_ID' do
    it 'is returned alongside the credential' do
      expect(resolve('TEMPER_TOKEN' => token, 'TEMPER_DEVICE_ID' => 'dev-1').device_id).to eq('dev-1')
    end

    it 'is nil when empty: the helper never mints one' do
      expect(resolve('TEMPER_TOKEN' => token, 'TEMPER_DEVICE_ID' => '').device_id).to be_nil
    end
  end

  # Each example puts a valid lower-precedence credential beside the unreadable value, so
  # treating it as unset would resolve that credential instead of refusing.
  describe 'a value that is not valid text' do
    it 'is refused, naming the variable, rather than treated as unset' do
      bad = (+"ambient\xFF").force_encoding(Encoding::UTF_8)
      error = refusal({ 'TEMPER_AUTH' => bad, 'TEMPER_TOKEN' => token }, bad, token)
      expect(error.message).to include('TEMPER_AUTH is set but is not valid text')
    end

    # Under LANG=C, or with no locale at all, Ruby tags ENV values BINARY, and every byte
    # sequence is valid BINARY. The bytes are what must be UTF-8, whatever the tag says.
    it 'is refused when the string is tagged BINARY, as ENV values are under the C locale' do
      bad = "secret\xFF".b
      error = refusal({ 'TEMPER_M2M_CLIENT_SECRET' => bad }.merge(m2m.except('TEMPER_M2M_CLIENT_SECRET')), bad)
      expect(error.message).to include('TEMPER_M2M_CLIENT_SECRET is set but is not valid text')
    end

    it 'accepts valid UTF-8 tagged BINARY, and hands the credential a UTF-8 string' do
      creds = resolve('TEMPER_TOKEN' => token.b).credentials
      expect(creds.token).to eq(token)
      expect(creds.token.encoding).to eq(Encoding::UTF_8)
    end
  end

  describe 'the public surface' do
    # The helper's variable names and mode pattern are its own; a caller that built on them
    # would break when 0.6.8 reshapes them, so they are not reachable.
    it 'adds only from_env and EnvCredentials to Temper::Credentials' do
      expect(described_class.constants.sort).to eq(%i[Ambient BearerToken ClientCredentials EnvCredentials])
      expect { Temper::Credentials::MODE_NAME }.to raise_error(NameError, /private constant/)
    end
  end

  describe 'the result' do
    it 'cannot be built without a credential' do
      expect { described_class::EnvCredentials.new }.to raise_error(ArgumentError)
      expect { described_class::EnvCredentials.new(credentials: nil) }.to raise_error(ArgumentError)
      expect { described_class::EnvCredentials.new(device_id: 'dev-1') }.to raise_error(ArgumentError)
    end

    it 'is frozen' do
      result = resolve('TEMPER_TOKEN' => token)
      expect(result).to be_frozen
      expect { result.device_id = 'x' }.to raise_error(FrozenError)
    end

    it 'renders through the credential\'s own inspect, never its secret' do
      result = resolve(m2m.merge('TEMPER_DEVICE_ID' => 'dev-1'))
      expect(result.inspect).to include(result.credentials.inspect)
      [result.inspect, result.to_s, result.pretty_inspect].each { |text| expect(text).not_to include(secret) }
      bearer = resolve('TEMPER_TOKEN' => token)
      [bearer.inspect, bearer.to_s, bearer.pretty_inspect].each { |text| expect(text).not_to include(token) }
    end

    it 'serializes to JSON and YAML through the credential\'s own safe fields' do
      require 'yaml'
      result = resolve(m2m.merge('TEMPER_DEVICE_ID' => 'dev-1'))
      expect(result.as_json).to eq('credentials' => result.credentials.as_json, 'device_id' => 'dev-1')
      [JSON.generate(result.as_json), result.to_json, JSON.generate(result), result.to_yaml].each do |text|
        expect(text).not_to include(secret)
      end
      bearer = resolve('TEMPER_TOKEN' => token)
      [bearer.to_json, bearer.to_yaml].each { |text| expect(text).not_to include(token) }
      expect(described_class::EnvCredentials.instance_method(:as_json).owner).to eq(described_class::EnvCredentials)
    end
  end

  # The one example that touches the process environment: the contract says the SDK's
  # own code reads none, so a client handed a BearerToken must send that token whatever
  # TEMPER_AUTH and TEMPER_M2M_* say -- no mint, no ambient, no refusal.
  describe 'Temper::Client' do
    let(:planted) do
      {
        'TEMPER_AUTH' => 'ambient',
        'TEMPER_TOKEN' => 'planted-token',
        'TEMPER_M2M_CLIENT_ID' => 'planted-id',
        'TEMPER_M2M_CLIENT_SECRET' => 'planted-secret',
        'TEMPER_M2M_TOKEN_URL' => 'https://planted.test/oauth/token',
        'TEMPER_M2M_AUDIENCE' => 'https://planted.test'
      }
    end

    around do |example|
      saved = planted.keys.to_h { |name| [name, ENV.fetch(name, nil)] }
      planted.each { |name, value| ENV[name] = value }
      Temper.reset_connection!
      Temper.configure { |c| c.base_url = 'https://api.test' }
      example.run
    ensure
      saved.each { |name, value| ENV[name] = value }
      Temper.reset_connection!
    end

    # The default argument is the process environment: the planted ambient-beside-token pair
    # is refused as two custody claims, which only happens if ENV was read.
    it 'reads ENV when called with no argument' do
      expect { described_class.from_env }.to raise_error(ArgumentError, /TEMPER_TOKEN.*also claims one/)
      ENV['TEMPER_AUTH'] = nil
      %w[TEMPER_M2M_CLIENT_ID TEMPER_M2M_CLIENT_SECRET TEMPER_M2M_TOKEN_URL TEMPER_M2M_AUDIENCE]
        .each { |name| ENV[name] = nil }
      expect(described_class.from_env.credentials.token).to eq('planted-token')
    end

    it 'sends the BearerToken it was given and ignores TEMPER_AUTH and TEMPER_M2M_* in ENV' do
      stub_request(:get, 'https://api.test/api/profile').to_return(status: 401, body: '')
      client = Temper::Client.new(credentials: Temper::Credentials::BearerToken.new('given-token'),
                                  backoff: ->(_attempt) {})

      expect { client.whoami }.to raise_error(Temper::Unauthorized)
      expect(a_request(:get, 'https://api.test/api/profile')
        .with(headers: { 'Authorization' => 'Bearer given-token' })).to have_been_made.once
      expect(a_request(:post, 'https://planted.test/oauth/token')).not_to have_been_made
    end
  end
end
