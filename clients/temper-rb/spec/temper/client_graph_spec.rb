# frozen_string_literal: true

# Client#graph is a surface like #resources and #search: every request through it
# carries the client's credential exactly as a Client#call request does -- the bearer
# bound, a ClientCredentials mint repaired once on a 401, an Ambient request sent
# with no Authorization header, a safe read retried on 5xx, and errors mapped.
RSpec.describe Temper::Client, '#graph' do
  before do
    Temper.reset_connection!
    Temper.configure { |c| c.base_url = 'https://api.test' }
  end

  after { Temper.reset_connection! }

  let(:entry_url) { 'https://api.test/api/graph/entry' }
  let(:no_sleep) { ->(_attempt) {} }

  def client(credentials: Temper::Credentials::BearerToken.new('tok-1'), backoff: no_sleep)
    Temper::Client.new(credentials: credentials, backoff: backoff)
  end

  def m2m_credentials
    Temper::Credentials::ClientCredentials.new(
      token_url: 'https://auth.test/token', client_id: 'c', client_secret: 's', audience: 'a'
    )
  end

  def json(body) = { status: 200, body: body, headers: { 'Content-Type' => 'application/json' } }

  def entry_body
    JSON.generate(nodes: [], edges: [], bounds: { drawn: 0, eligible: 0, in_scope: 0, truncated: false })
  end

  def without_authorization = ->(req) { !req.headers.key?('Authorization') }

  it 'sends the BearerToken it was built with, and no empty Bearer' do
    stub_request(:get, entry_url)
      .with(headers: { 'Authorization' => 'Bearer tok-1', 'X-Temper-Surface' => 'sdk' })
      .to_return(json(entry_body))

    client.graph.entry
    expect(a_request(:get, entry_url)).to have_been_made.once
  end

  it 'mints for ClientCredentials, and re-mints once on a 401' do
    stub_request(:post, 'https://auth.test/token')
      .to_return(json(JSON.generate(access_token: 'tok-a', expires_in: 3600)))
      .then.to_return(json(JSON.generate(access_token: 'tok-b', expires_in: 3600)))
    stub_request(:get, entry_url)
      .with(headers: { 'Authorization' => 'Bearer tok-a' })
      .to_return(status: 401, body: '{}')
    stub_request(:get, entry_url)
      .with(headers: { 'Authorization' => 'Bearer tok-b' })
      .to_return(json(entry_body))

    client(credentials: m2m_credentials).graph.entry
    expect(a_request(:post, 'https://auth.test/token')).to have_been_made.twice
    expect(a_request(:get, entry_url)).to have_been_made.twice
  end

  it 'sends no Authorization header for an Ambient client, and strips a caller-supplied one' do
    stub_request(:get, entry_url).with(&without_authorization).to_return(json(entry_body))
    graph = client(credentials: Temper::Credentials::Ambient.new).graph

    graph.entry
    graph.entry(header_params: { 'Authorization' => 'Bearer smuggled' })
    expect(a_request(:get, entry_url)).to have_been_made.twice
  end

  it 'retries a read on 5xx, with backoff, as Client#call does' do
    stub_request(:get, entry_url)
      .to_return({ status: 503, body: 'down' }, { status: 503, body: 'down' }, json(entry_body))
    attempts = []

    client(backoff: ->(n) { attempts << n }).graph.entry
    expect(a_request(:get, entry_url)).to have_been_made.times(3)
    expect(attempts).to eq([1, 2])
  end

  it "maps the server's error to the gem's exception" do
    stub_request(:get, entry_url).to_return(status: 404, body: '{}')

    expect { client.graph.entry }.to raise_error(Temper::NotFound)
    expect(a_request(:get, entry_url)).to have_been_made.once
  end

  it 'binds the credential for the *_with_http_info form too' do
    stub_request(:get, entry_url)
      .with(headers: { 'Authorization' => 'Bearer tok-1' })
      .to_return(json(entry_body))

    _data, status, _headers = client.graph.entry_with_http_info
    expect(status).to eq(200)
  end

  # The graph seam forwards its arguments untouched: positional ones, and the opts Hash the
  # generated method reads its query, header and body parameters from.
  describe 'argument pass-through' do
    let(:id) { '019f4912-3f20-7fd3-814f-13a5ddbe3cd7' }

    def empty_ok = { status: 200, body: '' }

    it 'sends the positional argument and the opts query parameters' do
      stub_request(:get, 'https://api.test/api/graph/traverse')
        .with(query: { from: id, depth: '2' }, headers: { 'Authorization' => 'Bearer tok-1' })
        .to_return(empty_ok)

      client.graph.traverse(id, depth: 2)
      expect(a_request(:get, 'https://api.test/api/graph/traverse').with(query: { from: id, depth: '2' }))
        .to have_been_made.once
    end

    it 'sends the request body and a header passed in opts' do
      url = "https://api.test/api/cogmaps/#{id}/graph/slice"
      body = { depth: 1, seeds: [id] }
      stub_request(:post, url)
        .with(body: body, headers: { 'Authorization' => 'Bearer tok-1', 'X-Probe' => '1' })
        .to_return(empty_ok)

      request = Temper::Generated::SliceRequest.new(body)
      client.graph.cogmap_neighborhood_slice(id, request, header_params: { 'X-Probe' => '1' })
      expect(a_request(:post, url).with(body: body, headers: { 'X-Probe' => '1' })).to have_been_made.once
    end
  end

  # Each operation, in both its forms, carries the bearer: no form of any operation reaches
  # the connection except through Client#call.
  describe 'every operation, in both forms' do
    def self.minimal_args
      id = '019f4912-3f20-7fd3-814f-13a5ddbe3cd7'
      {
        atlas_home: [],
        cogmap_neighborhood_slice: [id, Temper::Generated::SliceRequest.new(depth: 1, seeds: [id])],
        cogmap_panorama: [id],
        context_composition: ['ctx'],
        context_panorama: ['ctx'],
        entry: [],
        region_composition: ['r1'],
        traverse: [id]
      }
    end

    it 'names every operation the seam routes' do
      expect(self.class.minimal_args.keys.sort).to eq((Temper::Graph::READS + Temper::Graph::WRITES).sort)
    end

    minimal_args.each do |operation, args|
      [operation, :"#{operation}_with_http_info"].each do |name|
        it "sends the bearer from #{name}" do
          stub_request(:any, %r{\Ahttps://api\.test/})
            .with(headers: { 'Authorization' => 'Bearer tok-1' })
            .to_return(status: 200, body: '')

          client.graph.public_send(name, *args)
          expect(a_request(:any, %r{\Ahttps://api\.test/})).to have_been_made.once
        end
      end
    end
  end

  # Every operation the generated GraphApi has is reachable through #graph, classified a
  # read or a write in one table. A regenerated GraphApi that gains an operation fails here
  # until that operation is classified.
  it 'answers every GraphApi operation, each classified a read or a write' do
    operations = Temper::Generated::GraphApi.public_instance_methods(false) - %i[api_client api_client=]
    table = Temper::Graph::OPERATIONS

    expect(operations).not_to be_empty
    operations.each { |name| expect(client.graph).to respond_to(name) }
    expect(table.keys.sort).to eq(operations.reject { |n| n.end_with?('_with_http_info') }.sort)
    expect(table.values - %i[read write]).to be_empty
    expect(Temper::Graph::READS).to eq(table.select { |_, kind| kind == :read }.keys)
    expect(Temper::Graph::WRITES).to eq(table.select { |_, kind| kind == :write }.keys)
  end

  # The table's flag is what Client#call gets: a read is made up to 3 times on a 503, a
  # write once, in either form. WRITES is empty today, so a subclass routes entry each way
  # through the same path the real table takes.
  { read: 3, write: 1 }.each do |kind, attempts|
    it "makes an operation the table calls a #{kind} #{attempts} time(s) on a 503, in either form" do
      stub_request(:get, entry_url).to_return(status: 503, body: 'down')
      routed = Class.new(Temper::Graph) { route(entry: kind) }.new(client)

      expect { routed.entry }.to raise_error(Temper::ServerError)
      expect { routed.entry_with_http_info }.to raise_error(Temper::ServerError)
      expect(a_request(:get, entry_url)).to have_been_made.times(attempts * 2)
    end
  end

  it 'refuses a table entry that is neither a read nor a write' do
    expect { Class.new(Temper::Graph) { route(entry: :maybe) } }.to raise_error(KeyError)
  end
end
