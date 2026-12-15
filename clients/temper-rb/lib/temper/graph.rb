# frozen_string_literal: true

module Temper
  # Client#graph: the generated GraphApi's operations, each made through Client#call, so
  # a graph read carries the client's credential exactly as every other surface's does
  # -- the bearer bound, a ClientCredentials mint repaired once on a 401, no
  # Authorization header under Ambient, and errors mapped to the gem's. A read is made up
  # to 3 times (2 retries) on a 5xx or a transport failure. A 429 is raised as RateLimited
  # after the one request, never re-sent. Where the operator has configured a graph budget
  # for the principal, each attempt the budget admits spends it; one refused with a 429 does
  # not.
  #
  # Each method keeps the generated name and signature, and forwards its arguments
  # untouched. The table is explicit rather than reflected off GraphApi: a regenerated
  # operation must be classified a read or a write before it is reachable, because a read
  # retries and a write must not. spec/temper/client_graph_spec.rb fails until it is.
  class Graph
    # Every graph operation, and whether it reads or writes. A read is retried and a write is
    # not, so this table is the one place each operation is classified. Every graph
    # operation reads today. cogmap_neighborhood_slice is a POST only to carry its seed set;
    # it writes nothing, so it retries as search does.
    OPERATIONS = {
      atlas_home: :read,
      cogmap_neighborhood_slice: :read,
      cogmap_panorama: :read,
      context_composition: :read,
      context_panorama: :read,
      entry: :read,
      region_composition: :read,
      traverse: :read
    }.freeze

    READS = OPERATIONS.select { |_, kind| kind == :read }.keys.freeze
    # Made once, never retried, as Client#call makes any write. None today.
    WRITES = OPERATIONS.select { |_, kind| kind == :write }.keys.freeze

    IDEMPOTENT = { read: true, write: false }.freeze
    private_constant :IDEMPOTENT

    def initialize(client)
      @client = client
    end

    # Defines both forms of each operation in the table, through Client#call with the
    # idempotency its kind gives. A kind that is neither :read nor :write raises KeyError.
    def self.route(operations)
      operations.each do |operation, kind|
        idempotent = IDEMPOTENT.fetch(kind)
        [operation, :"#{operation}_with_http_info"].each do |name|
          define_method(name) do |*args|
            @client.call(idempotent: idempotent) { |api| Generated::GraphApi.new(api).public_send(name, *args) }
          end
        end
      end
    end
    private_class_method :route

    route(OPERATIONS)
  end
end
